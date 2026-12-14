use rmcp::model::{
    ArgumentInfo, CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig,
    CompleteRequestParams, ContentBlock, GetPromptRequestParams, Implementation,
    ProgressNotificationParam, ProtocolVersion, ReadResourceRequestParams, Reference,
    ResourceContents, ServerCapabilities, ServerConfig,
};
use rmcp::service::{NotificationContext, RoleClient};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ClientHandler, ServerHandler, ServiceError};
use tokio::sync::mpsc;

use crate::support::{DOCUMENT, Relay};

const WRAPPED_DOCUMENT: &str = "mcp-relay://stdio/?uri=fixture%3A%2F%2Fdocument%3Fx%3D1";

#[derive(Clone)]
struct Bare;

impl ServerHandler for Bare {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_prompts().build())
    }
}

#[derive(Clone)]
struct Downstream {
    capabilities: ClientCapabilities,
    progress: mpsc::UnboundedSender<ProgressNotificationParam>,
}

impl ClientHandler for Downstream {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            self.capabilities.clone(),
            Implementation::new("acceptance-downstream", "1"),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let _ = self.progress.send(params);
    }
}

fn downstream(
    capabilities: ClientCapabilities,
) -> (
    Downstream,
    mpsc::UnboundedReceiver<ProgressNotificationParam>,
) {
    let (progress, received) = mpsc::unbounded_channel();
    (
        Downstream {
            capabilities,
            progress,
        },
        received,
    )
}

fn embedded_uri(block: &ContentBlock) -> &str {
    let ContentBlock::Resource(embedded) = block else {
        panic!("expected an embedded resource");
    };
    let ResourceContents::TextResourceContents { uri, .. } = &embedded.resource else {
        panic!("expected text contents");
    };
    uri
}

#[tokio::test]
async fn resource_links_in_tool_results_and_prompts_resolve_through_the_relay() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let client = relay.client().await;
    let result = client
        .call_tool(CallToolRequestParams::new("stdio__link"))
        .await
        .unwrap();
    let ContentBlock::ResourceLink(link) = &result.content[0] else {
        panic!("expected a resource link");
    };
    assert_eq!(link.uri, WRAPPED_DOCUMENT);
    assert_eq!(embedded_uri(&result.content[1]), WRAPPED_DOCUMENT);
    let read = client
        .read_resource(ReadResourceRequestParams::new(&link.uri))
        .await
        .unwrap();
    assert!(serde_json::to_string(&read).unwrap().contains(DOCUMENT));
    let prompt: GetPromptRequestParams = serde_json::from_value(
        serde_json::json!({"name":"stdio__greet","arguments":{"name":"Ada"}}),
    )
    .unwrap();
    let prompt = client.get_prompt(prompt).await.unwrap();
    assert_eq!(
        prompt.messages[0].content.as_text().unwrap().text,
        "Hello Ada"
    );
    let ContentBlock::ResourceLink(link) = &prompt.messages[1].content else {
        panic!("expected a prompt resource link");
    };
    assert_eq!(link.uri, WRAPPED_DOCUMENT);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn resource_templates_survive_expansion_and_completion_routes_by_reference() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = StreamableHttpService::new(
        || Ok(Bare),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default().with_json_response(true),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().nest_service("/mcp", service))
            .await
            .unwrap();
    });
    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("bare", &format!("http://{address}/mcp"));
    relay.start().await;
    let client = relay.client().await;
    assert!(
        client
            .peer_info()
            .unwrap()
            .capabilities
            .completions
            .is_some()
    );
    let templates = client.list_all_resource_templates().await.unwrap();
    assert_eq!(templates.len(), 1);
    let template = &templates[0].uri_template;
    assert_eq!(template, "mcp-relay://stdio/raw/fixture://items/{id}");
    let expanded = template.replace("{id}", "a%2Fb");
    let read = client
        .read_resource(ReadResourceRequestParams::new(&expanded))
        .await
        .unwrap();
    let text = serde_json::to_string(&read).unwrap();
    assert!(
        text.contains("fixture document fixture://items/a%2Fb"),
        "{text}"
    );
    let complete = |reference: Reference, prefix: &str| {
        CompleteRequestParams::new(reference, ArgumentInfo::new("name", prefix))
    };
    let prompt = client
        .complete(complete(Reference::for_prompt("stdio__greet"), "a"))
        .await
        .unwrap();
    assert_eq!(prompt.completion.values, ["alice"]);
    let resource = client
        .complete(complete(Reference::for_resource(template.as_str()), ""))
        .await
        .unwrap();
    assert_eq!(resource.completion.values, ["1", "2"]);
    let bare = client
        .complete(complete(Reference::for_prompt("bare__anything"), ""))
        .await
        .unwrap();
    assert!(bare.completion.values.is_empty());
    client.cancel().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn upstream_progress_reaches_the_downstream_under_its_own_token() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let (handler, mut received) = downstream(ClientCapabilities::default());
    let client = relay.client_with(handler).await;
    let result = client
        .call_tool(CallToolRequestParams::new("stdio__progress"))
        .await
        .unwrap();
    assert_eq!(result.content[0].as_text().unwrap().text, "progress done");
    let mut updates = Vec::new();
    while let Ok(update) = received.try_recv() {
        updates.push(update);
    }
    let messages: Vec<_> = updates
        .iter()
        .filter_map(|update| update.message.clone())
        .collect();
    assert_eq!(messages, ["step 1", "step 2", "step 3"]);
    assert!(
        updates
            .iter()
            .all(|update| update.progress_token == updates[0].progress_token)
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn bursts_of_upstream_progress_reach_the_downstream_strictly_increasing() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let (handler, mut received) = downstream(ClientCapabilities::default());
    let client = relay.client_with(handler).await;
    let mut request = CallToolRequestParams::new("stdio__echo");
    request.arguments = Some(serde_json::from_value(serde_json::json!({"burst": 200})).unwrap());
    let result = client.call_tool(request).await.unwrap();
    assert_eq!(result.content[0].as_text().unwrap().text, "burst done");
    let mut updates = Vec::new();
    while let Ok(update) = received.try_recv() {
        updates.push(update.progress);
    }
    assert!(!updates.is_empty());
    assert!(
        updates.windows(2).all(|pair| pair[0] < pair[1]),
        "{updates:?}"
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn input_required_results_pass_through_only_for_declared_capabilities() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let capabilities = ClientCapabilities::builder().enable_elicitation().build();
    let (handler, _received) = downstream(capabilities);
    let client = relay.client_with(handler).await;
    let CallToolResponse::InputRequired(required) = client
        .call_tool_once(CallToolRequestParams::new("stdio__ask"))
        .await
        .unwrap()
    else {
        panic!("expected input_required");
    };
    assert_eq!(required.request_state.as_deref(), Some("mirrored"));
    assert!(required.input_requests.unwrap().contains_key("confirm"));
    let mut retry = CallToolRequestParams::new("stdio__ask");
    retry.input_responses = Some(
        serde_json::from_value(
            serde_json::json!({"confirm":{"action":"accept","content":{"ok":true}}}),
        )
        .unwrap(),
    );
    retry.request_state = required.request_state;
    let CallToolResponse::Complete(result) = client.call_tool_once(retry).await.unwrap() else {
        panic!("expected a final result");
    };
    assert!(
        result.content[0]
            .as_text()
            .unwrap()
            .text
            .starts_with("mirrored:")
    );
    client.cancel().await.unwrap();
    let client = relay.client().await;
    let Err(ServiceError::McpError(error)) = client
        .call_tool_once(CallToolRequestParams::new("stdio__ask"))
        .await
    else {
        panic!("undeclared input must be rejected");
    };
    assert_eq!(error.data.unwrap()["relay"], "unsupported");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn modern_upstreams_see_only_mirrored_capabilities() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let meta_call = || {
        let mut request = CallToolRequestParams::new("stdio__echo");
        request.arguments =
            Some(serde_json::from_value(serde_json::json!({"meta": true})).unwrap());
        request
    };
    let client = relay.client().await;
    let response = client.call_tool(meta_call()).await.unwrap();
    let seen: serde_json::Value =
        serde_json::from_str(&response.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(
        seen["io.modelcontextprotocol/clientCapabilities"],
        serde_json::json!({})
    );
    let Err(ServiceError::McpError(error)) = client
        .call_tool_once(CallToolRequestParams::new("stdio__ask"))
        .await
    else {
        panic!("undeclared input must be rejected");
    };
    assert_eq!(error.data.unwrap()["relay"], "unsupported");
    client.cancel().await.unwrap();

    let (handler, _received) =
        downstream(ClientCapabilities::builder().enable_elicitation().build());
    let client = relay.client_with(handler).await;
    let response = client.call_tool(meta_call()).await.unwrap();
    let seen: serde_json::Value =
        serde_json::from_str(&response.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(
        seen["io.modelcontextprotocol/clientCapabilities"],
        serde_json::json!({"elicitation": {}})
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn negotiates_legacy_clients_and_rejects_oversize_requests() {
    let mut relay = Relay::new().await;
    relay.start().await;

    let http = reqwest::Client::new();
    let response = http
        .post(&relay.endpoint)
        .bearer_auth(&relay.token)
        .header("accept", "application/json, text/event-stream")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "legacy-acceptance", "version": "1"}
            }
        }))
        .send()
        .await
        .unwrap();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["result"]["protocolVersion"], "2025-11-25");

    let response = http
        .post(&relay.endpoint)
        .bearer_auth(&relay.token)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body("x".repeat(1024 * 1024 + 1))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        413,
        "SDK transport must enforce the body-size limit"
    );

    let client = relay.client().await;
    assert_eq!(
        client.peer_info().unwrap().protocol_version.as_str(),
        "2026-07-28"
    );
    client.cancel().await.unwrap();
}
