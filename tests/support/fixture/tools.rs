use std::fmt::Display;
use std::sync::OnceLock;
use std::time::Duration;

use rmcp::ErrorData;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientResult, ContentBlock,
    ElicitRequest, ElicitRequestParams, ElicitationAction, ErrorCode, InputRequiredResult,
    JsonObject, ProgressNotificationParam, ProtocolVersion, ServerRequest,
};
use rmcp::service::{RequestContext, RoleServer};

pub(crate) static MAX_PROTOCOL: OnceLock<ProtocolVersion> = OnceLock::new();

pub(crate) const DOCUMENT: &str = "fixture://document?x=1";

pub(crate) const INVALID_MESSAGE: &str = "fixture rejected\u{1b}[31m the\narguments";

pub(super) fn internal_error(error: impl Display) -> ErrorData {
    ErrorData::internal_error(error.to_string(), None)
}

pub(super) fn tool(name: &str) -> serde_json::Value {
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
        "echo" => serde_json::json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        }),
        _ => serde_json::json!({
            "type": "object",
            "properties": {}
        }),
    };

    serde_json::json!({
        "name": name,
        "description": "Acceptance fixture",
        "inputSchema": schema
    })
}

pub(super) fn text(value: impl Into<String>) -> Result<CallToolResponse, ErrorData> {
    Ok(CallToolResult::success(vec![ContentBlock::text(value)]).into())
}

pub(super) fn argument<'a>(
    arguments: Option<&'a JsonObject>,
    key: &str,
) -> Option<&'a serde_json::Value> {
    arguments.and_then(|arguments| arguments.get(key))
}

pub(super) async fn progress(
    context: &RequestContext<RoleServer>,
) -> Result<CallToolResponse, ErrorData> {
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
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    text("progress done")
}

pub(super) async fn burst(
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

pub(super) fn link() -> Result<CallToolResponse, ErrorData> {
    let content = serde_json::json!([
        {"type": "resource_link", "uri": DOCUMENT, "name": "document"},
        {"type": "resource", "resource": {"uri": DOCUMENT, "text": "fixture document"}}
    ]);
    let blocks = serde_json::from_value(content).map_err(internal_error)?;

    Ok(CallToolResult::success(blocks).into())
}

pub(super) fn ask(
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
        "resultType": "input_required",
        "inputRequests": {
            "confirm": {
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Confirm?",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {"ok": {"type": "boolean"}}
                    }
                }
            }
        },
        "requestState": state
    }))
    .map_err(internal_error)?;

    Ok(CallToolResponse::InputRequired(result))
}

pub(super) async fn legacy_ask(
    request: &CallToolRequestParams,
    context: &RequestContext<RoleServer>,
) -> Result<CallToolResponse, ErrorData> {
    let delay =
        argument(request.arguments.as_ref(), "delay_ms").and_then(serde_json::Value::as_u64);

    if let Some(delay) = delay {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }

    let params: ElicitRequestParams = serde_json::from_value(serde_json::json!({
        "mode": "form",
        "message": "Confirm?",
        "requestedSchema": {
            "type": "object",
            "properties": {"ok": {"type": "boolean"}}
        }
    }))
    .map_err(internal_error)?;

    let response = context
        .peer
        .send_request(ServerRequest::ElicitRequest(ElicitRequest::new(params)))
        .await
        .map_err(internal_error)?;

    if let Some(delay) = delay {
        tokio::time::sleep(Duration::from_millis(delay)).await;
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

pub(super) fn echo(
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
            Some(serde_json::json!({"provider": "fixture-private-data"})),
        ));
    }

    if let Some(code) = argument(arguments, "code").and_then(serde_json::Value::as_i64) {
        let code = i32::try_from(code)
            .map_err(|_| ErrorData::invalid_params("code out of i32 range", None))?;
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
