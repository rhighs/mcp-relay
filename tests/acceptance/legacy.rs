use std::time::{Duration, Instant};

use rmcp::model::{
    ArgumentInfo, CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig,
    CompleteRequestParams, ContentBlock, ElicitRequestParams, ElicitationCapability, ErrorCode,
    GetPromptRequestParams, Implementation, InputRequest, ProgressNotificationParam,
    ProtocolVersion, ReadResourceRequestParams, Reference, ResourceContents,
    UrlElicitationCapability,
};
use rmcp::service::{NotificationContext, RoleClient};
use rmcp::{ClientHandler, ServiceError};
use tokio::sync::mpsc;

use crate::support::{Relay, fixture::DOCUMENT};

const WRAPPED_DOCUMENT: &str = "mcp-relay://stdio/?uri=fixture%3A%2F%2Fdocument%3Fx%3D1";

const WRAPPED_MISSING: &str = "mcp-relay://stdio/?uri=fixture%3A%2F%2Fmissing";

#[derive(Clone)]
struct Downstream {
    capabilities: ClientCapabilities,
    progress: mpsc::UnboundedSender<ProgressNotificationParam>,
}

impl ClientHandler for Downstream {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            self.capabilities.clone(),
            Implementation::new("legacy-acceptance-downstream", "1"),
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

async fn legacy_relay(version: &str) -> Relay {
    let mut relay = Relay::new().await;
    let fixture = Relay::fixture_path();
    relay.success(&[
        "add",
        "stdio",
        "--command",
        fixture.to_str().expect("fixture path is UTF-8"),
        "--",
        "--max-protocol",
        version,
    ]);
    relay.start().await;
    relay
}

fn tool_call(name: &'static str, arguments: serde_json::Value) -> CallToolRequestParams {
    let mut request = CallToolRequestParams::new(name);
    request.arguments = Some(serde_json::from_value(arguments).expect("arguments are an object"));
    request
}

fn text_of(result: &rmcp::model::CallToolResult) -> &str {
    &result.content[0].as_text().expect("text content").text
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
async fn every_legacy_revision_maps_to_the_latest_surface() {
    for version in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
        let relay = legacy_relay(version).await;
        let (handler, mut progress) = downstream(ClientCapabilities::default());
        let client = relay.client_with(handler).await;
        assert_eq!(client.list_all_tools().await.unwrap().len(), 8, "{version}");
        assert_eq!(client.list_all_prompts().await.unwrap().len(), 1);
        assert_eq!(client.list_all_resources().await.unwrap().len(), 1);
        assert_eq!(client.list_all_resource_templates().await.unwrap().len(), 1);

        let echoed = client
            .call_tool(tool_call(
                "stdio__echo",
                serde_json::json!({"text": version}),
            ))
            .await
            .unwrap();
        assert_eq!(text_of(&echoed), version);

        let linked = client
            .call_tool(CallToolRequestParams::new("stdio__link"))
            .await
            .unwrap();
        let ContentBlock::ResourceLink(link) = &linked.content[0] else {
            panic!("expected a resource link");
        };
        assert_eq!(link.uri, WRAPPED_DOCUMENT);
        assert_eq!(embedded_uri(&linked.content[1]), WRAPPED_DOCUMENT);
        let read = client
            .read_resource(ReadResourceRequestParams::new(&link.uri))
            .await
            .unwrap();
        assert!(serde_json::to_string(&read).unwrap().contains(DOCUMENT));

        let prompt: GetPromptRequestParams = serde_json::from_value(
            serde_json::json!({"name": "stdio__greet", "arguments": {"name": "Ada"}}),
        )
        .unwrap();
        let prompt = client.get_prompt(prompt).await.unwrap();
        let ContentBlock::ResourceLink(link) = &prompt.messages[1].content else {
            panic!("expected a prompt resource link");
        };
        assert_eq!(link.uri, WRAPPED_DOCUMENT);

        let done = client
            .call_tool(CallToolRequestParams::new("stdio__progress"))
            .await
            .unwrap();
        assert_eq!(text_of(&done), "progress done");
        let mut steps = Vec::new();
        while let Ok(update) = progress.try_recv() {
            steps.push(update.progress);
        }
        assert_eq!(steps.len(), 3, "{version}: {steps:?}");
        assert!(steps.windows(2).all(|pair| pair[0] < pair[1]), "{steps:?}");

        let completed = client
            .complete(CompleteRequestParams::new(
                Reference::for_prompt("stdio__greet"),
                ArgumentInfo::new("name", "a"),
            ))
            .await
            .unwrap();
        if version == "2024-11-05" {
            assert!(completed.completion.values.is_empty());
        } else {
            assert_eq!(completed.completion.values, ["alice"]);
        }

        let cancel_file = relay.directory.path().join("cancelled");
        let peer = client.peer().clone();
        let slow = tokio::spawn({
            let path = cancel_file.to_string_lossy().into_owned();
            async move {
                peer.call_tool(tool_call(
                    "stdio__slow",
                    serde_json::json!({"cancel_file": path}),
                ))
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        slow.abort();
        let _ = slow.await;
        let started = Instant::now();
        while !cancel_file.is_file() {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "cancellation did not reach {version} fixture"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let raw: serde_json::Value = reqwest::Client::new()
            .post(&relay.endpoint)
            .bearer_auth(&relay.token)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "stdio__echo")
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "stdio__echo",
                    "arguments": {"text": "wire"},
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientInfo": {"name": "raw-client", "version": "1"},
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(raw["result"]["resultType"], "complete", "{version}: {raw}");
        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn legacy_elicitation_during_a_call_becomes_input_required() {
    let relay = legacy_relay("2025-06-18").await;
    let (handler, _progress) =
        downstream(ClientCapabilities::builder().enable_elicitation().build());
    let client = relay.client_with(handler).await;

    let CallToolResponse::InputRequired(required) = client
        .call_tool_once(CallToolRequestParams::new("stdio__legacy-ask"))
        .await
        .unwrap()
    else {
        panic!("expected input_required");
    };
    let state = required.request_state.clone().unwrap();
    assert!(state.starts_with("mcp-relay:"), "{state}");
    let requests = required.input_requests.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests.contains_key("elicitation"));

    let mut retry = CallToolRequestParams::new("stdio__legacy-ask");
    retry.input_responses = Some(
        serde_json::from_value(
            serde_json::json!({"elicitation": {"action": "accept", "content": {"ok": true}}}),
        )
        .unwrap(),
    );
    retry.request_state = Some(state.clone());
    let CallToolResponse::Complete(done) = client.call_tool_once(retry.clone()).await.unwrap()
    else {
        panic!("expected a completed result");
    };
    assert_eq!(text_of(&done), r#"accept:{"ok":true}"#);

    let Err(ServiceError::McpError(replay)) = client.call_tool_once(retry).await else {
        panic!("replaying a consumed state must fail");
    };
    assert_eq!(replay.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(replay.data.unwrap()["relay"], "expired");

    let plain = relay.client().await;
    let CallToolResponse::Complete(cancelled) = plain
        .call_tool_once(CallToolRequestParams::new("stdio__legacy-ask"))
        .await
        .unwrap()
    else {
        panic!("client without elicitation must cancel");
    };
    assert_eq!(text_of(&cancelled), "cancel");
    plain.cancel().await.unwrap();

    let (first, second) = tokio::join!(
        client.call_tool_once(tool_call(
            "stdio__legacy-ask",
            serde_json::json!({"delay_ms": 200})
        )),
        client.call_tool_once(tool_call(
            "stdio__legacy-ask",
            serde_json::json!({"delay_ms": 200})
        )),
    );
    for result in [first, second] {
        let CallToolResponse::Complete(result) = result.unwrap() else {
            panic!("concurrent legacy elicitations must cancel");
        };
        assert_eq!(text_of(&result), "cancel");
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn legacy_url_elicitation_error_becomes_input_required() {
    let relay = legacy_relay("2025-11-25").await;
    let payload = || {
        tool_call(
            "stdio__echo",
            serde_json::json!({
                "code": -32042,
                "data": {
                    "elicitations": [{
                        "mode": "url",
                        "url": "https://example.test/auth",
                        "message": "Authorize",
                        "elicitationId": "auth-1"
                    }]
                }
            }),
        )
    };

    let url_caps = ClientCapabilities::builder()
        .enable_elicitation_with(
            ElicitationCapability::new().with_url(UrlElicitationCapability::new()),
        )
        .build();
    let (handler, _progress) = downstream(url_caps);
    let client = relay.client_with(handler).await;
    let CallToolResponse::InputRequired(required) = client.call_tool_once(payload()).await.unwrap()
    else {
        panic!("expected URL input_required");
    };
    assert!(required.request_state.is_none());
    let requests = required.input_requests.unwrap();
    let Some(InputRequest::Elicitation(elicit)) = requests.get("url-auth-1") else {
        panic!("expected url-auth-1 request: {requests:?}");
    };
    let ElicitRequestParams::UrlElicitationParams {
        url,
        message,
        elicitation_id,
        ..
    } = &elicit.params
    else {
        panic!("expected UrlElicitationParams");
    };
    assert_eq!(
        (url.as_str(), message.as_str(), elicitation_id.as_str()),
        ("https://example.test/auth", "Authorize", "auth-1")
    );
    client.cancel().await.unwrap();

    for caps in [
        ClientCapabilities::default(),
        ClientCapabilities::builder().enable_elicitation().build(),
    ] {
        let (handler, _progress) = downstream(caps);
        let client = relay.client_with(handler).await;
        let Err(ServiceError::McpError(error)) = client.call_tool_once(payload()).await else {
            panic!("client without url capability must receive -32042");
        };
        assert_eq!(error.code, ErrorCode(-32042));
        assert!(error.data.unwrap()["elicitations"].is_array());
        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn legacy_upstreams_never_receive_mrtr_fields() {
    let relay = legacy_relay("2025-06-18").await;
    let client = relay.client().await;
    let mut request = CallToolRequestParams::new("stdio__ask");
    request.input_responses =
        Some(serde_json::from_value(serde_json::json!({"confirm": {"action": "accept"}})).unwrap());
    request.request_state = Some("foreign-state".into());
    let Err(ServiceError::McpError(error)) = client.call_tool_once(request).await else {
        panic!("legacy fixture must take its no-responses branch");
    };
    assert_eq!(error.code, ErrorCode::INVALID_REQUEST);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn legacy_resource_not_found_maps_to_invalid_params() {
    let relay = legacy_relay("2025-06-18").await;
    let client = relay.client().await;
    let Err(ServiceError::McpError(error)) = client
        .read_resource(ReadResourceRequestParams::new(WRAPPED_MISSING))
        .await
    else {
        panic!("missing resource must fail");
    };
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(
        error.data.unwrap(),
        serde_json::json!({"uri": WRAPPED_MISSING})
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn rich_tool_metadata_survives() {
    let relay = legacy_relay("2025-11-25").await;
    let client = relay.client().await;
    let tools = client.list_all_tools().await.unwrap();
    let rich = tools
        .iter()
        .find(|tool| tool.name == "stdio__rich")
        .unwrap();
    assert_eq!(rich.title.as_deref(), Some("Rich fixture tool"));
    assert_eq!(
        rich.annotations.as_ref().and_then(|a| a.read_only_hint),
        Some(true)
    );
    let expected_schema: rmcp::model::JsonObject = serde_json::from_value(
        serde_json::json!({"type": "object", "properties": {"count": {"type": "integer"}}}),
    )
    .unwrap();
    assert_eq!(rich.output_schema.as_deref(), Some(&expected_schema));
    let icons = rich.icons.as_ref().unwrap();
    assert_eq!(icons.len(), 1);
    assert_eq!(icons[0].src, "https://example.test/icon.svg");
    assert_eq!(icons[0].mime_type.as_deref(), Some("image/svg+xml"));

    let result = client
        .call_tool(CallToolRequestParams::new("stdio__rich"))
        .await
        .unwrap();
    assert_eq!(
        result.structured_content,
        Some(serde_json::json!({"count": 42}))
    );
    client.cancel().await.unwrap();
}
