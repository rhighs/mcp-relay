use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CompleteRequestParams, CompleteResult,
    CompletionInfo, ContentBlock, ErrorCode, GetPromptRequestParams, GetPromptResponse,
    InputRequiredResult, JsonObject, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ProgressNotificationParam,
    ReadResourceRequestParams, ReadResourceResponse, Reference, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};

pub(crate) const LONG_TOOL: &str = "long-tool-name-that-only-fits-before-the-relay-adds-its-upstream-prefix-and-is-therefore-skipped-by-every-catalogue-for-tests";

pub(crate) const DOCUMENT: &str = "fixture://document?x=1";

pub(crate) const INVALID_MESSAGE: &str = "fixture rejected\u{1b}[31m the\narguments";

const NAMES: [&str; 3] = ["alice", "bob", "carol"];

#[derive(Debug, Clone)]
pub(crate) struct Fixture;

fn tool(name: &str) -> serde_json::Value {
    let schema = match name {
        "echo" => {
            serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]})
        }
        _ => serde_json::json!({"type":"object","properties":{}}),
    };
    serde_json::json!({"name":name,"description":"Acceptance fixture","inputSchema":schema})
}

fn text(value: impl Into<String>) -> Result<CallToolResponse, ErrorData> {
    Ok(CallToolResult::success(vec![ContentBlock::text(value)]).into())
}

fn argument<'a>(arguments: Option<&'a JsonObject>, key: &str) -> Option<&'a serde_json::Value> {
    arguments.and_then(|arguments| arguments.get(key))
}

async fn progress(context: &RequestContext<RoleServer>) -> Result<CallToolResponse, ErrorData> {
    if let Some(token) = context.meta.get_progress_token() {
        for step in 1..=3 {
            let update = ProgressNotificationParam::new(token.clone(), f64::from(step))
                .with_total(3.0)
                .with_message(format!("step {step}"));
            let _ = context.peer.notify_progress(update).await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    text("progress done")
}

async fn burst(
    context: &RequestContext<RoleServer>,
    count: u32,
) -> Result<CallToolResponse, ErrorData> {
    if let Some(token) = context.meta.get_progress_token() {
        for step in 1..=count {
            let update = ProgressNotificationParam::new(token.clone(), f64::from(step));
            let _ = context.peer.notify_progress(update).await;
        }
    }
    text("burst done")
}

fn link() -> Result<CallToolResponse, ErrorData> {
    let content = serde_json::json!([
        {"type":"resource_link","uri":DOCUMENT,"name":"document"},
        {"type":"resource","resource":{"uri":DOCUMENT,"text":"fixture document"}}
    ]);
    Ok(CallToolResult::success(serde_json::from_value(content).expect("static content")).into())
}

fn ask(
    request: &CallToolRequestParams,
    context: &RequestContext<RoleServer>,
) -> Result<CallToolResponse, ErrorData> {
    if let Some(responses) = &request.input_responses {
        let state = request.request_state.clone().unwrap_or_default();
        return text(format!("{state}:{}", serde_json::json!(responses)));
    }
    let mirrored = context
        .meta
        .client_capabilities()
        .is_some_and(|capabilities| capabilities.elicitation.is_some());
    let state = if mirrored { "mirrored" } else { "unmirrored" };
    let result: InputRequiredResult = serde_json::from_value(serde_json::json!({
        "resultType":"input_required",
        "inputRequests":{"confirm":{"method":"elicitation/create","params":{"mode":"form","message":"Confirm?","requestedSchema":{"type":"object","properties":{"ok":{"type":"boolean"}}}}}},
        "requestState":state
    }))
    .expect("static input request");
    Ok(CallToolResponse::InputRequired(result))
}

fn echo(
    request: CallToolRequestParams,
    context: &RequestContext<RoleServer>,
) -> Result<CallToolResponse, ErrorData> {
    let arguments = request.arguments.as_ref();
    if argument(arguments, "protocol_error").is_some() {
        return Err(ErrorData::internal_error(
            "provider-echo-secret-must-not-be-logged",
            None,
        ));
    }
    if argument(arguments, "invalid").is_some() {
        return Err(ErrorData::invalid_params(
            format!("{INVALID_MESSAGE}{}", "x".repeat(1024)),
            Some(serde_json::json!({"provider":"fixture-private-data"})),
        ));
    }
    if let Some(code) = argument(arguments, "code").and_then(serde_json::Value::as_i64) {
        let code = i32::try_from(code).expect("fixture codes fit in i32");
        let data = argument(arguments, "data").cloned();
        return Err(ErrorData::new(ErrorCode(code), "fixture error", data));
    }
    if argument(arguments, "pid").is_some() {
        return text(std::process::id().to_string());
    }
    if argument(arguments, "meta").is_some() {
        return text(serde_json::json!(context.meta).to_string());
    }
    if let Some(marker) = argument(arguments, "stderr").and_then(serde_json::Value::as_str) {
        eprintln!("{marker}");
    }
    if let Some(key) = argument(arguments, "env").and_then(serde_json::Value::as_str) {
        return text(std::env::var(key).unwrap_or_default());
    }
    if let Some(value) = argument(arguments, "text").and_then(serde_json::Value::as_str) {
        return text(value);
    }
    let value = request
        .arguments
        .map(serde_json::Value::Object)
        .unwrap_or_default();
    text(value.to_string())
}

impl ServerHandler for Fixture {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .enable_completions()
                .build(),
        )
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
            vec!["failure", "progress", "link", "ask", LONG_TOOL]
        };
        let tools = names
            .into_iter()
            .map(|name| serde_json::from_value(tool(name)).expect("static tool schema"))
            .collect();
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
                    _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => text("slow done"),
                    _ = context.ct.cancelled() => Err(ErrorData::internal_error("cancelled", None)),
                }
            }
            "failure" => Ok(CallToolResult::error(vec![ContentBlock::text(
                "intentional tool failure",
            )])
            .into()),
            "progress" => progress(&context).await,
            "link" => link(),
            "ask" => ask(&request, &context),
            _ => {
                if let Some(delay) = argument(request.arguments.as_ref(), "delay_ms")
                    .and_then(serde_json::Value::as_u64)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                if let Some(count) = argument(request.arguments.as_ref(), "burst")
                    .and_then(serde_json::Value::as_u64)
                {
                    let count = u32::try_from(count).expect("fixture bursts fit in u32");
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
        Ok(serde_json::from_value(
            serde_json::json!({"resources":[{"uri":DOCUMENT,"name":"document"}]}),
        )
        .expect("static resources"))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(serde_json::from_value(serde_json::json!({"resourceTemplates":[{"uriTemplate":"fixture://items/{id}","name":"item"}]})).expect("static templates"))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let text = format!("fixture document {}", request.uri);
        Ok(serde_json::from_value::<rmcp::model::ReadResourceResult>(
            serde_json::json!({"contents":[{"uri":request.uri,"text":text}]}),
        )
        .expect("static resource content")
        .into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(serde_json::from_value(serde_json::json!({"prompts":[{"name":"greet","arguments":[{"name":"name","required":true}]}]})).expect("static prompts"))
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
        Ok(
            serde_json::from_value::<rmcp::model::GetPromptResult>(serde_json::json!({"messages":[
                {"role":"user","content":{"type":"text","text":format!("Hello {name}")}},
                {"role":"user","content":{"type":"resource_link","uri":DOCUMENT,"name":"document"}}
            ]}))
            .expect("static prompt")
            .into(),
        )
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
        Ok(CompleteResult::new(CompletionInfo::new(values).map_err(
            |_| ErrorData::internal_error("too many", None),
        )?))
    }
}
