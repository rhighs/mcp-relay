use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ResourceContents};
use rmcp::{ErrorData, ServiceError};

pub(crate) const WRAPPED_DOCUMENT: &str = "mcp-relay://stdio/?uri=fixture%3A%2F%2Fdocument%3Fx%3D1";

pub(crate) fn tool_call(name: &'static str, arguments: serde_json::Value) -> CallToolRequestParams {
    let mut request = CallToolRequestParams::new(name);
    request.arguments = Some(serde_json::from_value(arguments).expect("arguments are an object"));
    request
}

pub(crate) fn text_of(result: &CallToolResult) -> &str {
    &result.content[0].as_text().expect("text content").text
}

pub(crate) fn embedded_uri(block: &ContentBlock) -> &str {
    let ContentBlock::Resource(embedded) = block else {
        panic!("expected an embedded resource");
    };

    let ResourceContents::TextResourceContents { uri, .. } = &embedded.resource else {
        panic!("expected text contents");
    };

    uri
}

pub(crate) fn rpc_error(result: Result<impl std::fmt::Debug, ServiceError>) -> ErrorData {
    match result {
        Err(ServiceError::McpError(error)) => error,
        other => panic!("expected a JSON-RPC error, got {other:?}"),
    }
}
