use std::borrow::Cow;
use std::sync::OnceLock;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientResult, CompleteRequestParams,
    CompleteResult, CompletionInfo, ContentBlock, ElicitRequest, ElicitRequestParams,
    ElicitationAction, ErrorCode, GetPromptRequestParams, GetPromptResponse, InputRequiredResult,
    JsonObject, ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, ProgressNotificationParam, ProtocolVersion,
    ReadResourceRequestParams, ReadResourceResponse, Reference, ServerCapabilities, ServerConfig,
    ServerRequest,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};

pub(crate) static MAX_PROTOCOL: OnceLock<ProtocolVersion> = OnceLock::new();

pub(crate) const LONG_TOOL: &str = "long-tool-name-that-only-fits-before-the-relay-adds-its-upstream-prefix-and-is-therefore-skipped-by-every-catalogue-for-tests";

pub(crate) const DOCUMENT: &str = "fixture://document?x=1";

pub(crate) const INVALID_MESSAGE: &str = "fixture rejected\u{1b}[31m the\narguments";

const NAMES: [&str; 3] = ["alice", "bob", "carol"];

#[derive(Debug, Clone)]
pub(crate) struct Fixture;

fn tool(name: &str) -> serde_json::Value {
    if name == "rich" {
        return serde_json::json!({
            "name": "rich",
            "title": "Rich fixture tool",
            "description": "Acceptance fixture",
            "inputSchema": {"type": "object", "properties": {}},
            "outputSchema": {"type": "object", "properties": {"count": {"type": "integer"}}},
            "annotations": {"readOnlyHint": true},
            "icons": [{"src": "https://example.test/icon.svg", "mimeType": "image/svg+xml"}]
        });
    }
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
    let with_message = MAX_PROTOCOL
        .get()
        .is_none_or(|version| version.as_str() >= ProtocolVersion::V_2025_03_26.as_str());
    if let Some(token) = context.meta.get_progress_token() {
        for step in 1..=3 {
            let mut update =
                ProgressNotificationParam::new(token.clone(), f64::from(step)).with_total(3.0);
            if with_message {
                update = update.with_message(format!("step {step}"));
            }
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
    if request.input_responses.is_some() || request.request_state.is_some() {
        let state = request.request_state.clone().unwrap_or_default();
        return text(format!(
            "{state}:{}",
            serde_json::json!(request.input_responses)
        ));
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

async fn legacy_ask(
    request: &CallToolRequestParams,
    context: &RequestContext<RoleServer>,
) -> Result<CallToolResponse, ErrorData> {
    let delay =
        argument(request.arguments.as_ref(), "delay_ms").and_then(serde_json::Value::as_u64);
    if let Some(delay) = delay {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    let params: ElicitRequestParams = serde_json::from_value(serde_json::json!({
        "mode": "form",
        "message": "Confirm?",
        "requestedSchema": {"type": "object", "properties": {"ok": {"type": "boolean"}}}
    }))
    .expect("static elicitation params");
    let response = context
        .peer
        .send_request(ServerRequest::ElicitRequest(ElicitRequest::new(params)))
        .await
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    if let Some(delay) = delay {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    let ClientResult::ElicitResult(elicit) = response else {
        return Err(ErrorData::internal_error(
            "unexpected elicitation response",
            None,
        ));
    };
    let action = match elicit.action {
        ElicitationAction::Accept => "accept",
        ElicitationAction::Decline => "decline",
        ElicitationAction::Cancel => "cancel",
        _ => "unknown",
    };
    if let Some(path) =
        argument(request.arguments.as_ref(), "result_file").and_then(serde_json::Value::as_str)
    {
        let _ = std::fs::write(path, action);
    }
    match elicit.content {
        Some(content) => text(format!("{action}:{content}")),
        None => text(action),
    }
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
        if request.uri == "fixture://missing" {
            return Err(ErrorData::resource_not_found(
                "resource not found",
                Some(serde_json::json!({"uri": request.uri})),
            ));
        }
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
