mod format;
mod ops;

use std::collections::BTreeSet;
use std::sync::Arc;

use rmcp::ErrorData;
use rmcp::model::{CallToolRequestParams, CallToolResponse, JsonObject, Tool, ToolAnnotations};
use serde_json::{Value, json};

use super::aggregate::{self, Item, Target, Targets};
use super::failure::Relay;
use super::state::Snapshot;
use super::surface::Surface;
use crate::config::{
    DESCRIBE_TOOL, Disclosure, LIST_SERVERS_TOOL, MAX_SEARCH_LIMIT, ProgressiveConfig,
};
use crate::naming::split_name;
use crate::upstream::Connections;
use crate::vault::Vault;

const MAX_DESCRIBE_TOOLS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MetaTool {
    Search,
    Execute,
    ListServers,
    Describe,
}

pub(super) fn is_active(disclosure: Disclosure, connections: &Connections) -> bool {
    disclosure == Disclosure::Progressive
        || connections
            .values()
            .any(|c| c.config().effective_disclosure(disclosure) == Disclosure::Progressive)
}

pub(super) fn check_direct_call(
    snapshot: &Snapshot,
    connection: &crate::upstream::Connection,
    meta: &rmcp::model::RequestMetaObject,
    qualified_name: &str,
) -> Result<(), ErrorData> {
    let config = &snapshot.progressive;
    if config.allow_direct_calls
        || meta.contains_key(crate::naming::UPSTREAM_SCOPE)
        || connection
            .config()
            .effective_disclosure(snapshot.disclosure)
            == Disclosure::Flat
        || config
            .pinned_tools
            .iter()
            .any(|pinned| pinned == qualified_name)
    {
        return Ok(());
    }

    Err(ErrorData::invalid_params(
        format!(
            "direct calls are disabled in progressive mode; use {}",
            config.execute_tool
        ),
        None,
    ))
}

pub(super) fn prepare_execute(
    request: CallToolRequestParams,
) -> Result<(String, CallToolRequestParams), ErrorData> {
    let call = ops::parse_call(request.arguments.as_ref())?;
    let mut forwarded = CallToolRequestParams::new(call.tool).with_arguments(call.arguments);
    forwarded.input_responses = request.input_responses;
    forwarded.request_state = request.request_state;
    Ok((call.server, forwarded))
}

pub(super) fn resolve_meta_tool(config: &ProgressiveConfig, name: &str) -> Option<MetaTool> {
    if name == config.search_tool {
        return Some(MetaTool::Search);
    }
    if name == config.execute_tool {
        return Some(MetaTool::Execute);
    }
    if config.expose_list_servers && name == LIST_SERVERS_TOOL {
        return Some(MetaTool::ListServers);
    }
    if config.expose_describe_tool && name == DESCRIBE_TOOL {
        return Some(MetaTool::Describe);
    }

    None
}

pub(super) fn instructions(config: &ProgressiveConfig) -> String {
    let mut extras = Vec::new();
    if config.expose_list_servers {
        extras.push(LIST_SERVERS_TOOL);
    }
    if config.expose_describe_tool {
        extras.push(DESCRIBE_TOOL);
    }
    let extra_note = if extras.is_empty() {
        String::new()
    } else {
        format!(" Helper tools enabled: {}.", extras.join(", "))
    };
    let direct_note = if config.allow_direct_calls {
        " Direct upstream__name calls also work."
    } else {
        " Direct upstream__name calls are disabled except for flat or pinned tools."
    };

    format!(
        "Progressive disclosure mode is active. Use {} to discover servers, search tools with compact parameter signatures, or inspect full schemas via tool/tools/include_schema. Use {} to invoke a tool.{}{} Scoped list requests with _meta \"dev.mcp-relay/upstream\" also work. Upstream input requests reach clients only as input_required results; tasks and subscriptions are not exposed by this relay.",
        config.search_tool, config.execute_tool, extra_note, direct_note
    )
}

#[derive(Debug)]
pub(super) struct Discovery(DiscoveryKind);

#[derive(Debug)]
enum DiscoveryKind {
    ListServers(CallToolResponse),
    Search {
        args: ops::SearchArgs,
        targets: Targets,
    },
    Describe {
        server: String,
        tools: Vec<String>,
        target: Targets,
    },
}

pub(super) fn list_targets(snapshot: &Snapshot) -> Vec<Target> {
    let pinned_servers: BTreeSet<&str> = snapshot
        .progressive
        .pinned_tools
        .iter()
        .filter_map(|entry| split_name(entry).ok().map(|(server, _)| server))
        .collect();

    snapshot
        .connections
        .iter()
        .filter(|(name, connection)| {
            connection
                .config()
                .effective_disclosure(snapshot.disclosure)
                == Disclosure::Flat
                || pinned_servers.contains(name.as_str())
        })
        .map(|(name, connection)| Target::tracked(name, connection))
        .collect()
}

pub(super) async fn list_tools(
    snapshot: &Snapshot,
    entries: Vec<Target>,
    vault: &Vault,
    surface: Surface,
) -> Result<Vec<Tool>, ErrorData> {
    let mut tools = meta_tools(&snapshot.progressive);
    if entries.is_empty() {
        return Ok(tools);
    }

    let pinned: BTreeSet<&str> = snapshot
        .progressive
        .pinned_tools
        .iter()
        .map(String::as_str)
        .collect();
    let collected =
        aggregate::collect::<Tool>(Targets::All(entries), vault, snapshot.timeout, surface).await?;
    for (server, batch) in collected.batches {
        let is_flat = snapshot.connections.get(&server).is_some_and(|c| {
            c.config().effective_disclosure(snapshot.disclosure) == Disclosure::Flat
        });
        for mut tool in batch {
            if !tool.qualify(&server) {
                continue;
            }
            if is_flat || pinned.contains(tool.name.as_ref()) {
                tools.push(tool);
            }
        }
    }

    Ok(tools)
}

pub(super) fn prepare_discovery(
    meta: MetaTool,
    request: &CallToolRequestParams,
    connections: &Connections,
) -> Result<Discovery, ErrorData> {
    let args = request.arguments.as_ref();
    match meta {
        MetaTool::ListServers => Ok(Discovery(DiscoveryKind::ListServers(ops::list_servers(
            args,
            connections,
        )?))),
        MetaTool::Search => {
            let (args, targets) = ops::parse_search(args, connections)?;
            Ok(Discovery(DiscoveryKind::Search { args, targets }))
        }
        MetaTool::Describe => {
            let describe = ops::parse_describe(args)?;
            let (name, connection) = connections
                .get_key_value(&describe.server)
                .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))?;
            Ok(Discovery(DiscoveryKind::Describe {
                server: name.clone(),
                tools: describe.tools,
                target: Targets::One(Target::tracked(name, connection)),
            }))
        }
        MetaTool::Execute => Err(ErrorData::internal_error(
            "execute meta-tool must be routed through forward_interactive",
            None,
        )),
    }
}

pub(super) async fn dispatch_discovery(
    discovery: Discovery,
    snapshot: &Snapshot,
    vault: &Vault,
    surface: Surface,
) -> Result<CallToolResponse, ErrorData> {
    match discovery.0 {
        DiscoveryKind::ListServers(response) => Ok(response),
        DiscoveryKind::Search { args, targets } => {
            let collected = aggregate::collect(targets, vault, snapshot.timeout, surface).await?;
            ops::format_search(
                collected,
                &args,
                &snapshot.progressive,
                &snapshot.connections,
            )
        }
        DiscoveryKind::Describe {
            server,
            tools,
            target,
        } => {
            let mut collected =
                aggregate::collect(target, vault, snapshot.timeout, surface).await?;
            let available = collected.batches.remove(&server).unwrap_or_default();
            ops::format_describe(&server, available, &tools)
        }
    }
}

pub(super) fn meta_tools(config: &ProgressiveConfig) -> Vec<Tool> {
    let read_only = ToolAnnotations::new()
        .read_only(true)
        .destructive(false)
        .idempotent(true);

    let mut tools = vec![
        Tool::new(
            config.search_tool.clone(),
            "Discover configured MCP servers, search tools with compact parameter signatures, or fetch full JSON input schemas for specific tools.",
            schema(json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Optional upstream server name to restrict the search or lookup."
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive keywords matched against tool name, server name, title, and description."
                    },
                    "tool": {
                        "type": "string",
                        "description": "Exact tool name (or server__tool) to inspect with its full inputSchema and outputSchema."
                    },
                    "tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": MAX_DESCRIBE_TOOLS,
                        "description": "Multiple exact tool names to inspect with full schemas in one call (up to 20)."
                    },
                    "include_schema": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, include full inputSchema and outputSchema on returned search results."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "default": config.default_limit,
                        "description": "Maximum number of tools to return (1-100)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Pagination offset into matching tools."
                    }
                },
                "additionalProperties": false
            })),
        )
        .with_title("Search MCP tools")
        .with_annotations(read_only.clone()),
        Tool::new(
            config.execute_tool.clone(),
            "Execute an upstream MCP tool. Pass server + tool (or tool as server__name) and arguments matching its inputSchema.",
            schema(json!({
                "type": "object",
                "required": ["tool"],
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Upstream server name; optional if tool is formatted as server__name."
                    },
                    "tool": {
                        "type": "string",
                        "description": "Tool name on the server, or server__name when server is omitted."
                    },
                    "arguments": {
                        "type": "object",
                        "description": "JSON object of arguments matching the tool's inputSchema."
                    }
                },
                "additionalProperties": false
            })),
        )
        .with_title("Execute MCP tool")
        .with_annotations(ToolAnnotations::new().open_world(true)),
    ];

    if config.expose_list_servers {
        tools.push(
            Tool::new(
                LIST_SERVERS_TOOL,
                "List configured enabled upstream MCP servers with transport, auth mode, and connection state.",
                schema(json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                })),
            )
            .with_title("List MCP servers")
            .with_annotations(read_only.clone()),
        );
    }

    if config.expose_describe_tool {
        tools.push(
            Tool::new(
                DESCRIBE_TOOL,
                "Return full MCP definitions (including inputSchema and outputSchema) for one or more tools on a server.",
                schema(json!({
                    "type": "object",
                    "required": ["server"],
                    "properties": {
                        "server": {
                            "type": "string",
                            "description": "Upstream server name."
                        },
                        "tool": {
                            "type": "string",
                            "description": "Single tool name on the server."
                        },
                        "tools": {
                            "type": "array",
                            "items": { "type": "string" },
                            "minItems": 1,
                            "maxItems": MAX_DESCRIBE_TOOLS,
                            "description": "Multiple tool names on the server to inspect in one call (up to 20)."
                        }
                    },
                    "additionalProperties": false
                })),
            )
            .with_title("Describe MCP tool schemas")
            .with_annotations(read_only),
        );
    }

    tools
}

fn schema(value: Value) -> Arc<JsonObject> {
    match value {
        Value::Object(map) => Arc::new(map),
        _ => Arc::new(JsonObject::new()),
    }
}
