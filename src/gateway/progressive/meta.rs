use std::sync::Arc;

use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::{Value, json};

use super::MAX_DESCRIBE_TOOLS;
use crate::config::{DESCRIBE_TOOL, LIST_SERVERS_TOOL, MAX_SEARCH_LIMIT, ProgressiveConfig};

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
