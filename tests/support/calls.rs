use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::{ErrorData, ServiceError};

pub(crate) fn tool_call(name: &'static str, arguments: serde_json::Value) -> CallToolRequestParams {
    let mut request = CallToolRequestParams::new(name);
    request.arguments = Some(serde_json::from_value(arguments).expect("arguments are an object"));
    request
}

pub(crate) fn text_of(result: &CallToolResult) -> &str {
    &result.content[0].as_text().expect("text content").text
}

pub(crate) fn rpc_error(result: Result<impl std::fmt::Debug, ServiceError>) -> ErrorData {
    match result {
        Err(ServiceError::McpError(error)) => error,
        other => panic!("expected a JSON-RPC error, got {other:?}"),
    }
}
