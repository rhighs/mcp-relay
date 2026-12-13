use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetPromptRequestParams,
    GetPromptResponse, ListPromptsResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};

#[derive(Debug, Clone)]
pub(crate) struct Fixture;

impl ServerHandler for Fixture {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .build(),
        )
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let mut tools = Vec::new();
        let names = if request.and_then(|request| request.cursor).is_none() {
            vec!["echo", "slow"]
        } else {
            vec!["failure"]
        };
        for name in names {
            tools.push(serde_json::from_value(serde_json::json!({"name":name,"description":"Acceptance fixture","inputSchema":{"type":"object","properties":{}}})).expect("static tool schema"));
        }
        let next_cursor = if tools.len() == 2 {
            Some("second".into())
        } else {
            None
        };
        Ok(ListToolsResult {
            tools,
            next_cursor,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if request.name == "slow" {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {},
                _ = context.ct.cancelled() => return Err(ErrorData::internal_error("cancelled", None)),
            }
        }
        if request.name == "failure" {
            return Ok(
                CallToolResult::error(vec![ContentBlock::text("intentional tool failure")]).into(),
            );
        }
        if request
            .arguments
            .as_ref()
            .is_some_and(|arguments| arguments.contains_key("protocol_error"))
        {
            return Err(ErrorData::internal_error(
                "provider-echo-secret-must-not-be-logged",
                None,
            ));
        }
        if let Some(key) = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("env"))
            .and_then(serde_json::Value::as_str)
        {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                std::env::var(key).unwrap_or_default(),
            )])
            .into());
        }
        if let Some(delay) = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("delay_ms"))
            .and_then(serde_json::Value::as_u64)
        {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        let value = request
            .arguments
            .map(serde_json::Value::Object)
            .unwrap_or_default();
        Ok(CallToolResult::success(vec![ContentBlock::text(value.to_string())]).into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(serde_json::from_value(
            serde_json::json!({"resources":[{"uri":"fixture://document?x=1","name":"document"}]}),
        )
        .expect("static resources"))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        Ok(serde_json::from_value::<rmcp::model::ReadResourceResult>(
            serde_json::json!({"contents":[{"uri":request.uri,"text":"fixture document"}]}),
        )
        .expect("static resource content")
        .into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(
            serde_json::from_value(serde_json::json!({"prompts":[{"name":"greet"}]}))
                .expect("static prompts"),
        )
    }

    async fn get_prompt(
        &self,
        _request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        Ok(serde_json::from_value::<rmcp::model::GetPromptResult>(serde_json::json!({"messages":[{"role":"user","content":{"type":"text","text":"Hello"}}]})).expect("static prompt").into())
    }
}
