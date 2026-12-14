use std::borrow::Cow;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CompleteRequestParams, CompleteResult,
    CompletionInfo, ContentBlock, GetPromptRequestParams, GetPromptResponse, GetPromptResult,
    ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Reference, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};

use super::tools::{
    DOCUMENT, MAX_PROTOCOL, argument, ask, burst, echo, internal_error, legacy_ask, link, progress,
    text, tool,
};

const LONG_TOOL: &str = "long-tool-name-that-only-fits-before-the-relay-adds-its-upstream-prefix-and-is-therefore-skipped-by-every-catalogue-for-tests";

const NAMES: [&str; 3] = ["alice", "bob", "carol"];

#[derive(Debug, Clone)]
pub(crate) struct Fixture;

impl ServerHandler for Fixture {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::known_up_to(
            MAX_PROTOCOL.get().unwrap_or(&ProtocolVersion::LATEST),
        ))
    }

    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts();

        if MAX_PROTOCOL
            .get()
            .is_none_or(|version| version.as_str() >= ProtocolVersion::V_2025_03_26.as_str())
        {
            return ServerConfig::new(capabilities.enable_completions().build());
        }

        ServerConfig::new(capabilities.build())
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let first = request.and_then(|request| request.cursor).is_none();

        let names = if first {
            vec!["echo", "slow"]
        } else {
            vec![
                "failure",
                "progress",
                "link",
                "ask",
                "legacy-ask",
                "rich",
                LONG_TOOL,
            ]
        };

        let tools = names
            .into_iter()
            .map(|name| serde_json::from_value(tool(name)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(internal_error)?;

        Ok(ListToolsResult {
            tools,
            next_cursor: first.then(|| "second".into()),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match request.name.as_ref() {
            "slow" => {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(10)) => text("slow done"),
                    _ = context.ct.cancelled() => {
                        if let Some(path) = argument(request.arguments.as_ref(), "cancel_file")
                            .and_then(serde_json::Value::as_str)
                        {
                            let _ = std::fs::write(path, "cancelled");
                        }

                        Err(ErrorData::internal_error("cancelled", None))
                    }
                }
            }
            "failure" => Ok(CallToolResult::error(vec![ContentBlock::text(
                "intentional tool failure",
            )])
            .into()),
            "progress" => progress(&context).await,
            "link" => link(),
            "ask" => ask(&request, &context),
            "legacy-ask" => legacy_ask(&request, &context).await,
            "rich" => Ok(CallToolResult::structured(serde_json::json!({"count": 42})).into()),
            _ => {
                if let Some(delay) = argument(request.arguments.as_ref(), "delay_ms")
                    .and_then(serde_json::Value::as_u64)
                {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }

                if let Some(count) = argument(request.arguments.as_ref(), "burst")
                    .and_then(serde_json::Value::as_u64)
                {
                    let count = u32::try_from(count).map_err(|_| {
                        ErrorData::invalid_params("burst count out of u32 range", None)
                    })?;
                    return burst(&context, count).await;
                }

                echo(request, &context)
            }
        }
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let value = serde_json::json!({
            "resources": [{
                "uri": DOCUMENT,
                "name": "document"
            }]
        });

        serde_json::from_value(value).map_err(internal_error)
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let value = serde_json::json!({
            "resourceTemplates": [{
                "uriTemplate": "fixture://items/{id}",
                "name": "item"
            }]
        });

        serde_json::from_value(value).map_err(internal_error)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri == "fixture://missing" {
            return Err(ErrorData::resource_not_found(
                "resource not found",
                Some(serde_json::json!({"uri": request.uri})),
            ));
        }

        let text = format!("fixture document {}", request.uri);
        let value = serde_json::json!({
            "contents": [{
                "uri": request.uri,
                "text": text
            }]
        });
        let result: ReadResourceResult = serde_json::from_value(value).map_err(internal_error)?;

        Ok(result.into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let value = serde_json::json!({
            "prompts": [{
                "name": "greet",
                "arguments": [{
                    "name": "name",
                    "required": true
                }]
            }]
        });

        serde_json::from_value(value).map_err(internal_error)
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let name = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("there")
            .to_owned();

        let value = serde_json::json!({
            "messages": [
                {
                    "role": "user",
                    "content": {"type": "text", "text": format!("Hello {name}")}
                },
                {
                    "role": "user",
                    "content": {"type": "resource_link", "uri": DOCUMENT, "name": "document"}
                }
            ]
        });
        let result: GetPromptResult = serde_json::from_value(value).map_err(internal_error)?;

        Ok(result.into())
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        let candidates: Vec<String> = match &request.r#ref {
            Reference::Prompt(prompt) if prompt.name == "greet" => {
                NAMES.iter().map(|name| (*name).to_owned()).collect()
            }
            Reference::Resource(template) if template.uri == "fixture://items/{id}" => {
                vec!["1".into(), "2".into()]
            }
            _ => {
                return Err(ErrorData::invalid_params(
                    "unknown completion reference",
                    None,
                ));
            }
        };

        let values = candidates
            .into_iter()
            .filter(|value| value.starts_with(&request.argument.value))
            .collect();
        let info = CompletionInfo::new(values).map_err(internal_error)?;

        Ok(CompleteResult::new(info))
    }
}
