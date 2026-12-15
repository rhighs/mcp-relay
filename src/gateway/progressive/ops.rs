use std::collections::BTreeSet;

use rmcp::ErrorData;
use rmcp::model::{CallToolResponse, JsonObject, Tool};
use serde::Deserialize;
use serde_json::{Value, json};

use super::MAX_DESCRIBE_TOOLS;
use super::format::{Detail, close_names, json_response, match_rank, render_tool};
use crate::config::{MAX_SEARCH_LIMIT, ProgressiveConfig};
use crate::gateway::aggregate::{Collected, Target, Targets};
use crate::gateway::failure::Relay;
use crate::naming::split_name;
use crate::upstream::Connections;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SearchArgs {
    pub(super) server: Option<String>,
    pub(super) query: Option<String>,
    pub(super) tool: Option<String>,
    pub(super) tools: Option<Vec<String>>,
    #[serde(default)]
    pub(super) include_schema: bool,
    pub(super) limit: Option<usize>,
    pub(super) offset: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDescribeArgs {
    server: String,
    tool: Option<String>,
    tools: Option<Vec<String>>,
}

#[derive(Debug)]
pub(super) struct DescribeArgs {
    pub(super) server: String,
    pub(super) tools: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCallArgs {
    server: Option<String>,
    tool: String,
    #[serde(default)]
    arguments: Option<JsonObject>,
}

#[derive(Debug)]
pub(in crate::gateway) struct CallArgs {
    pub(in crate::gateway) server: String,
    pub(in crate::gateway) tool: String,
    pub(in crate::gateway) arguments: JsonObject,
}

pub(super) fn list_servers(
    args: Option<&JsonObject>,
    connections: &Connections,
) -> Result<CallToolResponse, ErrorData> {
    if args.is_some_and(|map| !map.is_empty()) {
        return Err(ErrorData::invalid_params(
            "list_servers does not accept arguments",
            None,
        ));
    }

    json_response(&json!({ "servers": server_summaries(connections) }))
}

fn server_summaries(connections: &Connections) -> Vec<Value> {
    connections
        .iter()
        .map(|(name, connection)| {
            let upstream = connection.config();
            json!({
                "name": name,
                "transport": upstream.kind(),
                "auth": upstream.auth_label(),
                "connected": connection.is_connected(),
            })
        })
        .collect()
}

pub(super) fn parse_search(
    args: Option<&JsonObject>,
    connections: &Connections,
) -> Result<(SearchArgs, Targets), ErrorData> {
    let parsed: SearchArgs = parse_args(args)?;
    if let Some(limit) = parsed.limit
        && (limit == 0 || limit > MAX_SEARCH_LIMIT)
    {
        return Err(ErrorData::invalid_params(
            format!("limit must be between 1 and {MAX_SEARCH_LIMIT}"),
            None,
        ));
    }

    let explicit_count =
        usize::from(parsed.tool.is_some()) + parsed.tools.as_ref().map_or(0, Vec::len);
    if explicit_count > MAX_DESCRIBE_TOOLS {
        return Err(ErrorData::invalid_params(
            format!("at most {MAX_DESCRIBE_TOOLS} tools can be inspected at once"),
            None,
        ));
    }

    let inferred_server = parsed.server.clone().or_else(|| {
        if explicit_count == 1
            && let Some(single) = parsed.tool.as_deref().or_else(|| {
                parsed
                    .tools
                    .as_deref()
                    .and_then(|list| list.first())
                    .map(String::as_str)
            })
            && let Ok((server, _)) = split_name(single)
        {
            Some(server.to_owned())
        } else {
            None
        }
    });

    let targets = match inferred_server.as_deref() {
        Some(server) => {
            let (name, connection) = connections
                .get_key_value(server)
                .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))?;
            Targets::One(Target {
                name: name.clone(),
                connection: connection.clone(),
            })
        }
        None => Targets::All(
            connections
                .iter()
                .map(|(name, connection)| Target {
                    name: name.clone(),
                    connection: connection.clone(),
                })
                .collect(),
        ),
    };

    Ok((parsed, targets))
}

pub(super) fn format_search(
    collected: Collected<Tool>,
    args: &SearchArgs,
    config: &ProgressiveConfig,
    connections: &Connections,
) -> Result<CallToolResponse, ErrorData> {
    let exact = collect_exact_requests(args)?;
    if !exact.is_empty() {
        return format_exact_lookup(collected, &exact, args.server.as_deref());
    }

    let terms: Vec<String> = args
        .query
        .as_deref()
        .map(|query| {
            query
                .split_whitespace()
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default();

    let mut matches: Vec<(usize, String, Tool)> = Vec::new();
    for (server, tools) in collected.batches {
        for tool in tools {
            if let Some(rank) = match_rank(&server, &tool, &terms) {
                matches.push((rank, server.clone(), tool));
            }
        }
    }

    matches.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.name.cmp(&right.2.name))
    });

    let detail = if args.include_schema {
        Detail::Full
    } else {
        Detail::Compact
    };
    let total = matches.len();
    let offset = args.offset.unwrap_or(0);
    let limit = args.limit.unwrap_or(config.default_limit);
    let page: Vec<Value> = matches
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, server, tool)| render_tool(&server, &tool, detail))
        .collect();
    let returned = page.len();
    let has_more = offset.saturating_add(returned) < total;

    let mut payload = json!({
        "total": total,
        "offset": offset,
        "returned": returned,
        "has_more": has_more,
        "tools": page,
    });
    if let Some(object) = payload.as_object_mut() {
        if args.server.is_none() && offset == 0 {
            object.insert("servers".to_owned(), json!(server_summaries(connections)));
        }
        if !collected.unavailable.is_empty() {
            object.insert(
                "unavailable_servers".to_owned(),
                json!(collected.unavailable),
            );
        }
    }

    json_response(&payload)
}

fn collect_exact_requests(args: &SearchArgs) -> Result<Vec<(Option<String>, String)>, ErrorData> {
    let mut requests = Vec::new();
    let mut seen = BTreeSet::new();

    for raw in args.tool.iter().chain(args.tools.iter().flatten()) {
        let (server, bare) = match args.server.as_deref() {
            Some(server) => (Some(server.to_owned()), strip_server_prefix(server, raw)),
            None => match split_name(raw) {
                Ok((server, bare)) => (Some(server.to_owned()), bare.to_owned()),
                Err(_) => (None, raw.clone()),
            },
        };
        if bare.is_empty() {
            return Err(ErrorData::invalid_params("tool name cannot be empty", None));
        }
        if seen.insert((server.clone(), bare.clone())) {
            requests.push((server, bare));
        }
    }

    Ok(requests)
}

fn format_exact_lookup(
    collected: Collected<Tool>,
    requested: &[(Option<String>, String)],
    scoped_server: Option<&str>,
) -> Result<CallToolResponse, ErrorData> {
    let mut found = Vec::new();
    let mut missing = Vec::new();

    for (server_hint, bare) in requested {
        let mut matched = false;
        for (server, tools) in &collected.batches {
            if server_hint.as_deref().is_some_and(|hint| hint != server) {
                continue;
            }
            if let Some(tool) = tools.iter().find(|tool| tool.name.as_ref() == bare) {
                found.push(render_tool(server, tool, Detail::Full));
                matched = true;
            }
        }
        if !matched {
            missing.push(bare.as_str());
        }
    }

    if !missing.is_empty() {
        let mut message = match scoped_server {
            Some(server) => format!("unknown tool(s) on {server}: {}", missing.join(", ")),
            None => format!("unknown tool(s): {}", missing.join(", ")),
        };
        if missing.len() == 1 {
            let all_tools: Vec<&Tool> = collected.batches.values().flatten().collect();
            let suggestions = close_names(missing[0], &all_tools);
            if !suggestions.is_empty() {
                message.push_str(&format!("; did you mean {}?", suggestions.join(", ")));
            }
        }
        return Err(ErrorData::invalid_params(message, None));
    }

    let mut payload = json!({ "tools": found });
    if !collected.unavailable.is_empty()
        && let Some(object) = payload.as_object_mut()
    {
        object.insert(
            "unavailable_servers".to_owned(),
            json!(collected.unavailable),
        );
    }

    json_response(&payload)
}

pub(super) fn parse_describe(args: Option<&JsonObject>) -> Result<DescribeArgs, ErrorData> {
    let parsed: RawDescribeArgs = parse_args(args)?;
    let mut names = Vec::new();
    let mut seen = BTreeSet::new();

    for raw in parsed
        .tool
        .into_iter()
        .chain(parsed.tools.into_iter().flatten())
    {
        let bare = strip_server_prefix(&parsed.server, &raw);
        if bare.is_empty() {
            return Err(ErrorData::invalid_params("tool name cannot be empty", None));
        }
        if seen.insert(bare.clone()) {
            names.push(bare);
        }
    }

    if names.is_empty() {
        return Err(ErrorData::invalid_params(
            "provide tool or tools to describe",
            None,
        ));
    }
    if names.len() > MAX_DESCRIBE_TOOLS {
        return Err(ErrorData::invalid_params(
            format!("at most {MAX_DESCRIBE_TOOLS} tools can be described at once"),
            None,
        ));
    }

    Ok(DescribeArgs {
        server: parsed.server,
        tools: names,
    })
}

pub(super) fn format_describe(
    server: &str,
    available: Vec<Tool>,
    requested: &[String],
) -> Result<CallToolResponse, ErrorData> {
    let mut found = Vec::with_capacity(requested.len());
    let mut missing = Vec::new();

    for name in requested {
        if let Some(tool) = available.iter().find(|tool| tool.name.as_ref() == name) {
            found.push(tool);
        } else {
            missing.push(name.as_str());
        }
    }

    if !missing.is_empty() {
        let mut message = format!("unknown tool(s) on {server}: {}", missing.join(", "));
        if missing.len() == 1 {
            let refs: Vec<&Tool> = available.iter().collect();
            let suggestions = close_names(missing[0], &refs);
            if !suggestions.is_empty() {
                message.push_str(&format!("; did you mean {}?", suggestions.join(", ")));
            }
        }
        return Err(ErrorData::invalid_params(message, None));
    }

    json_response(&json!({ "server": server, "tools": found }))
}

pub(in crate::gateway) fn parse_call(args: Option<&JsonObject>) -> Result<CallArgs, ErrorData> {
    let parsed: RawCallArgs = parse_args(args)?;
    let (server, tool) = match parsed.server {
        Some(server) => {
            let bare = strip_server_prefix(&server, &parsed.tool);
            (server, bare)
        }
        None => {
            let (server, bare) = split_name(&parsed.tool).map_err(|_| {
                ErrorData::invalid_params(
                    "provide server and tool, or format tool as server__name",
                    None,
                )
            })?;
            (server.to_owned(), bare.to_owned())
        }
    };
    if tool.is_empty() {
        return Err(ErrorData::invalid_params("tool name cannot be empty", None));
    }

    Ok(CallArgs {
        server,
        tool,
        arguments: parsed.arguments.unwrap_or_default(),
    })
}

fn strip_server_prefix(server: &str, name: &str) -> String {
    let prefix = format!("{server}__");
    name.strip_prefix(&prefix).unwrap_or(name).to_owned()
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Option<&JsonObject>) -> Result<T, ErrorData> {
    let value = Value::Object(args.cloned().unwrap_or_default());
    serde_json::from_value(value)
        .map_err(|error| ErrorData::invalid_params(format!("invalid arguments: {error}"), None))
}
