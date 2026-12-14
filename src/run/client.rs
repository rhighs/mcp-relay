use rmcp::model::{
    ArgumentInfo, CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig,
    CompleteRequestParams, CompleteResult, GetPromptRequestParams, GetPromptResponse,
    Implementation, JsonObject, PaginatedRequestParams, Prompt, ProtocolVersion,
    ReadResourceRequestParams, ReadResourceResponse, Reference, RequestMetaObject, Resource,
    ResourceTemplate, Tool,
};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientServiceExt, ServiceError};

use super::{Exit, Failure};
use crate::naming::{parse_resource, prefixed};

const SCOPE: &str = "dev.mcp-relay/upstream";

const UNREACHABLE: &str = "relay unreachable; run mcp-relay serve or mcp-relay service install";

const LOST: &str = "connection to the relay lost; the call may have taken effect";

const RESTART_HINT: &str = "restart the relay after config changes";

pub(crate) type Client = RunningService<RoleClient, ClientConfig>;

fn unreachable() -> Failure {
    Failure::new(Exit::Unreachable, None, UNREACHABLE)
}

pub(crate) async fn connect(endpoint: String, token: &str) -> Result<Client, Failure> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| Failure::new(Exit::Internal, None, "HTTP client unavailable"))?;
    let transport = StreamableHttpClientTransport::with_client(
        http,
        StreamableHttpClientTransportConfig::with_uri(endpoint).auth_header(token),
    );
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("mcp-relay", env!("CARGO_PKG_VERSION")),
    )
    .with_protocol_version(ProtocolVersion::V_2026_07_28)
    .serve_with_lifecycle(transport, crate::upstream::lifecycle())
    .await
    .map_err(|_| unreachable())
}

fn scoped(server: &str) -> Option<PaginatedRequestParams> {
    let mut meta = RequestMetaObject::new();
    meta.insert(SCOPE.to_owned(), serde_json::json!(server));
    let mut params = PaginatedRequestParams::default();
    params.meta = Some(meta);
    Some(params)
}

fn local(server: &str, name: &str) -> Option<String> {
    name.strip_prefix(&format!("{server}__")).map(str::to_owned)
}

fn native(server: &str, uri: &str) -> Option<String> {
    parse_resource(uri)
        .ok()
        .filter(|(upstream, _)| upstream == server)
        .map(|(_, original)| original)
}

pub(crate) async fn tools(client: &Client, server: &str) -> Result<Vec<Tool>, Failure> {
    let tools = client.list_tools(scoped(server)).await.map_err(classify)?;
    Ok(tools
        .tools
        .into_iter()
        .filter_map(|mut tool| {
            tool.name = local(server, &tool.name)?.into();
            Some(tool)
        })
        .collect())
}

pub(crate) async fn prompts(client: &Client, server: &str) -> Result<Vec<Prompt>, Failure> {
    let prompts = client
        .list_prompts(scoped(server))
        .await
        .map_err(classify)?;
    Ok(prompts
        .prompts
        .into_iter()
        .filter_map(|mut prompt| {
            prompt.name = local(server, &prompt.name)?;
            Some(prompt)
        })
        .collect())
}

pub(crate) async fn resources(client: &Client, server: &str) -> Result<Vec<Resource>, Failure> {
    let resources = client
        .list_resources(scoped(server))
        .await
        .map_err(classify)?;
    Ok(resources
        .resources
        .into_iter()
        .filter_map(|mut resource| {
            resource.uri = native(server, &resource.uri)?;
            Some(resource)
        })
        .collect())
}

pub(crate) async fn templates(
    client: &Client,
    server: &str,
) -> Result<Vec<ResourceTemplate>, Failure> {
    let templates = client
        .list_resource_templates(scoped(server))
        .await
        .map_err(classify)?;
    Ok(templates
        .resource_templates
        .into_iter()
        .filter_map(|mut template| {
            template.uri_template = native(server, &template.uri_template)?;
            Some(template)
        })
        .collect())
}

pub(crate) async fn call(
    client: &Client,
    server: &str,
    tool: &str,
    arguments: JsonObject,
) -> Result<CallToolResponse, Failure> {
    let params = CallToolRequestParams::new(prefixed(server, tool)).with_arguments(arguments);
    client.call_tool_once(params).await.map_err(classify)
}

pub(crate) async fn prompt(
    client: &Client,
    server: &str,
    name: &str,
    arguments: JsonObject,
) -> Result<GetPromptResponse, Failure> {
    let params = GetPromptRequestParams::new(prefixed(server, name)).with_arguments(arguments);
    client.get_prompt_once(params).await.map_err(classify)
}

pub(crate) async fn read(client: &Client, uri: String) -> Result<ReadResourceResponse, Failure> {
    client
        .read_resource_once(ReadResourceRequestParams::new(uri))
        .await
        .map_err(classify)
}

pub(crate) async fn complete(
    client: &Client,
    reference: Reference,
    argument: ArgumentInfo,
) -> Result<CompleteResult, Failure> {
    client
        .complete(CompleteRequestParams::new(reference, argument))
        .await
        .map_err(classify)
}

pub(crate) fn classify(error: ServiceError) -> Failure {
    match error {
        ServiceError::McpError(error) => {
            let code = Some(error.code.0);
            let tag = error
                .data
                .as_ref()
                .and_then(|data| data.get("relay"))
                .and_then(serde_json::Value::as_str);
            match tag {
                Some("busy" | "timeout" | "cancelled" | "unavailable") => {
                    Failure::new(Exit::Transient, code, error.message)
                }
                Some("unsupported") => Failure::new(Exit::Unsupported, code, error.message),
                Some("unknown_upstream") => Failure::new(
                    Exit::Rejected,
                    code,
                    format!("{}; {RESTART_HINT}", error.message),
                ),
                _ => Failure::new(Exit::Rejected, code, error.message),
            }
        }
        ServiceError::TransportSend(_) | ServiceError::TransportClosed => {
            Failure::new(Exit::Transient, None, LOST)
        }
        ServiceError::Timeout { .. } => Failure::new(
            Exit::Transient,
            None,
            "request timed out; the call may have taken effect",
        ),
        ServiceError::Cancelled { .. } => Failure::new(Exit::Transient, None, "request cancelled"),
        _ => Failure::new(Exit::Internal, None, "unexpected relay response"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::ErrorData;
    use std::time::Duration;

    fn relay(code: rmcp::model::ErrorCode, tag: Option<&str>) -> ServiceError {
        let data = tag.map(|tag| serde_json::json!({"relay": tag}));
        ServiceError::McpError(ErrorData::new(code, "message", data))
    }

    #[test]
    fn service_errors_map_to_exit_codes() {
        use rmcp::model::ErrorCode;
        let table = [
            (
                relay(ErrorCode::INTERNAL_ERROR, Some("busy")),
                Exit::Transient,
            ),
            (
                relay(ErrorCode::INTERNAL_ERROR, Some("timeout")),
                Exit::Transient,
            ),
            (
                relay(ErrorCode::INTERNAL_ERROR, Some("cancelled")),
                Exit::Transient,
            ),
            (
                relay(ErrorCode::INTERNAL_ERROR, Some("unavailable")),
                Exit::Transient,
            ),
            (
                relay(ErrorCode::INTERNAL_ERROR, Some("unsupported")),
                Exit::Unsupported,
            ),
            (
                relay(ErrorCode::INVALID_PARAMS, Some("unsupported")),
                Exit::Unsupported,
            ),
            (
                relay(ErrorCode::INVALID_PARAMS, Some("unknown_upstream")),
                Exit::Rejected,
            ),
            (relay(ErrorCode::INVALID_PARAMS, None), Exit::Rejected),
            (relay(ErrorCode::METHOD_NOT_FOUND, None), Exit::Rejected),
            (relay(ErrorCode::INTERNAL_ERROR, None), Exit::Rejected),
            (ServiceError::TransportClosed, Exit::Transient),
            (
                ServiceError::Timeout {
                    timeout: Duration::from_secs(1),
                },
                Exit::Transient,
            ),
            (ServiceError::Cancelled { reason: None }, Exit::Transient),
            (ServiceError::UnexpectedResponse, Exit::Internal),
        ];
        for (error, expected) in table {
            let label = error.to_string();
            assert_eq!(classify(error).exit, expected, "{label}");
        }
    }

    #[test]
    fn unknown_upstream_rejections_carry_the_restart_hint_and_code() {
        let failure = classify(relay(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            Some("unknown_upstream"),
        ));
        assert_eq!(failure.code, Some(-32602));
        assert!(
            failure
                .message
                .ends_with("restart the relay after config changes")
        );
    }
}
