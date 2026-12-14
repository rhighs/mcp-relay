use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientCapabilities, ClientConfig, DiscoverResult,
    Implementation, ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ClientHandler, ErrorData, ServerHandler};

use crate::support::Relay;

#[derive(Clone)]
struct ElicitingClient;

impl ClientHandler for ElicitingClient {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::builder().enable_elicitation().build(),
            Implementation::new("legacy-edges-client", "1"),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
    }
}

fn tool_call(name: &'static str, arguments: serde_json::Value) -> CallToolRequestParams {
    let mut request = CallToolRequestParams::new(name);
    request.arguments = Some(serde_json::from_value(arguments).expect("arguments are an object"));
    request
}

fn text_of(result: &rmcp::model::CallToolResult) -> &str {
    &result.content[0].as_text().expect("text content").text
}

async fn relay_with_args(args: &[&str]) -> Relay {
    let mut relay = Relay::new().await;
    let fixture = Relay::fixture_path();
    let mut command = vec![
        "add",
        "stdio",
        "--command",
        fixture.to_str().expect("fixture path is UTF-8"),
        "--",
    ];
    command.extend_from_slice(args);
    relay.success(&command);
    relay.start().await;
    relay
}

async fn raw_legacy_post(
    relay: &Relay,
    tool: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    reqwest::Client::new()
        .post(&relay.endpoint)
        .bearer_auth(&relay.token)
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25")
        .header("mcp-method", "tools/call")
        .header("mcp-name", tool)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": arguments,
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2025-11-25",
                    "io.modelcontextprotocol/clientInfo": {"name": "legacy-inline", "version": "1"},
                    "io.modelcontextprotocol/clientCapabilities": {
                        "elicitation": {"form": {}, "url": {}}
                    }
                }
            }
        }))
        .send()
        .await
        .expect("legacy post reaches relay")
        .json()
        .await
        .expect("legacy post returns JSON")
}

#[tokio::test]
async fn abandoned_legacy_elicitation_cancels_upstream_on_timeout() {
    let relay = relay_with_args(&["--max-protocol", "2025-06-18"]).await;
    let client = relay.client_with(ElicitingClient).await;
    let result_file = relay.directory.path().join("elicit-result");

    let CallToolResponse::InputRequired(_) = client
        .call_tool_once(tool_call(
            "stdio__legacy-ask",
            serde_json::json!({"result_file": result_file.to_string_lossy()}),
        ))
        .await
        .unwrap()
    else {
        panic!("expected input_required");
    };

    let started = Instant::now();
    while !result_file.is_file() {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "abandoned legacy elicitation did not cancel upstream on timeout"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read_to_string(&result_file).unwrap(), "cancel");

    let CallToolResponse::InputRequired(next) = client
        .call_tool_once(CallToolRequestParams::new("stdio__legacy-ask"))
        .await
        .unwrap()
    else {
        panic!("subsequent elicitation must succeed after timeout eviction");
    };
    let mut retry = CallToolRequestParams::new("stdio__legacy-ask");
    retry.request_state = next.request_state;
    retry.input_responses = Some(
        serde_json::from_value(serde_json::json!({"elicitation": {"action": "decline"}})).unwrap(),
    );
    let CallToolResponse::Complete(done) = client.call_tool_once(retry).await.unwrap() else {
        panic!("expected complete result");
    };
    assert_eq!(text_of(&done), "decline");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn strict_initialize_only_stdio_upstreams_connect_and_elicit() {
    for flag in ["--strict-initialize", "--strict-initialize-error"] {
        let relay = relay_with_args(&[flag]).await;
        let client = relay.client_with(ElicitingClient).await;
        assert_eq!(client.list_all_tools().await.unwrap().len(), 8, "{flag}");
        let echoed = client
            .call_tool(tool_call("stdio__echo", serde_json::json!({"text": flag})))
            .await
            .unwrap();
        assert_eq!(text_of(&echoed), flag);

        let CallToolResponse::InputRequired(required) = client
            .call_tool_once(CallToolRequestParams::new("stdio__legacy-ask"))
            .await
            .unwrap()
        else {
            panic!("{flag}: expected input_required");
        };
        let mut retry = CallToolRequestParams::new("stdio__legacy-ask");
        retry.request_state = required.request_state;
        retry.input_responses = Some(
            serde_json::from_value(
                serde_json::json!({"elicitation": {"action": "accept", "content": {"ok": true}}}),
            )
            .unwrap(),
        );
        let CallToolResponse::Complete(done) = client.call_tool_once(retry).await.unwrap() else {
            panic!("{flag}: expected complete result");
        };
        assert_eq!(text_of(&done), r#"accept:{"ok":true}"#);
        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn pre_2026_inline_metadata_never_parks_or_translates_to_input_required() {
    let legacy = relay_with_args(&["--max-protocol", "2025-11-25"]).await;
    let ask = raw_legacy_post(&legacy, "stdio__legacy-ask", serde_json::json!({})).await;
    assert_eq!(ask["result"]["content"][0]["text"], "cancel", "{ask}");

    let url_err = raw_legacy_post(
        &legacy,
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
    .await;
    assert_eq!(url_err["error"]["code"], -32042, "{url_err}");
    assert!(url_err["error"]["data"]["elicitations"].is_array());

    let mut modern = Relay::with_stdio_fixture().await;
    modern.start().await;
    let meta = raw_legacy_post(&modern, "stdio__echo", serde_json::json!({"meta": true})).await;
    let seen: serde_json::Value =
        serde_json::from_str(meta["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        seen["io.modelcontextprotocol/clientCapabilities"],
        serde_json::json!({}),
        "{seen}"
    );
    let ask = raw_legacy_post(&modern, "stdio__ask", serde_json::json!({})).await;
    assert_eq!(ask["error"]["data"]["relay"], "unsupported", "{ask}");
}

#[tokio::test]
async fn chained_relays_forward_mcp_relay_request_state_to_modern_upstream() {
    let inner = relay_with_args(&["--max-protocol", "2025-06-18"]).await;
    let mut outer = Relay::new().await;
    outer.success(&["add", "inner", "--url", &inner.endpoint, "--auth", "bearer"]);
    let mut set = outer
        .command()
        .args(["auth", "set", "inner", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(set.stdin.as_mut().unwrap(), inner.token.as_bytes()).unwrap();
    drop(set.stdin.take());
    assert!(set.wait().unwrap().success());
    outer.start().await;

    let client = outer.client_with(ElicitingClient).await;
    let CallToolResponse::InputRequired(required) = client
        .call_tool_once(CallToolRequestParams::new("inner__stdio__legacy-ask"))
        .await
        .unwrap()
    else {
        panic!("expected input_required through chained relay");
    };
    let state = required.request_state.clone().unwrap();
    assert!(state.starts_with("mcp-relay:"), "{state}");

    let mut retry = CallToolRequestParams::new("inner__stdio__legacy-ask");
    retry.request_state = Some(state);
    retry.input_responses = Some(
        serde_json::from_value(
            serde_json::json!({"elicitation": {"action": "accept", "content": {"ok": true}}}),
        )
        .unwrap(),
    );
    let CallToolResponse::Complete(done) = client.call_tool_once(retry).await.unwrap() else {
        panic!("outer relay must forward mcp-relay requestState to modern inner relay");
    };
    assert_eq!(text_of(&done), r#"accept:{"ok":true}"#);
    client.cancel().await.unwrap();
}

type RecordedCaps = Arc<Mutex<Vec<(&'static str, Option<ClientCapabilities>)>>>;

#[derive(Clone, Default)]
struct CapRecorder {
    seen: RecordedCaps,
}

impl CapRecorder {
    fn record(&self, method: &'static str, context: &RequestContext<RoleServer>) {
        self.seen
            .lock()
            .expect("recorder mutex is not poisoned")
            .push((method, context.client_capabilities()));
    }
}

impl ServerHandler for CapRecorder {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .build(),
        )
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, ErrorData> {
        self.record("server/discover", &context);
        let info = self.get_info();
        Ok(DiscoverResult::new(
            self.supported_protocol_versions().into_owned(),
            info.capabilities,
        )
        .with_server_info(info.server_info))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.record("tools/list", &context);
        Ok(ListToolsResult::default())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        self.record("prompts/list", &context);
        Ok(ListPromptsResult::default())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        self.record("resources/list", &context);
        Ok(ListResourcesResult::default())
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        self.record("resources/templates/list", &context);
        Ok(ListResourceTemplatesResult::default())
    }
}

#[tokio::test]
async fn modern_upstreams_never_see_elicitation_on_discover_or_catalogue_lists() {
    let recorder = CapRecorder::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = StreamableHttpService::new(
        {
            let recorder = recorder.clone();
            move || Ok(recorder.clone())
        },
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default().with_json_response(true),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().nest_service("/mcp", service))
            .await
            .unwrap();
    });
    let mut relay = Relay::new().await;
    relay.add_http("modern", &format!("http://{address}/mcp"));
    relay.start().await;
    let client = relay.client_with(ElicitingClient).await;
    let _ = client.list_all_tools().await.unwrap();
    let _ = client.list_all_prompts().await.unwrap();
    let _ = client.list_all_resources().await.unwrap();
    let _ = client.list_all_resource_templates().await.unwrap();
    client.cancel().await.unwrap();
    let doctor = tokio::process::Command::from(relay.command())
        .arg("doctor")
        .output()
        .await
        .unwrap();
    assert!(
        doctor.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let seen = recorder.seen.lock().unwrap().clone();
    for method in [
        "server/discover",
        "tools/list",
        "prompts/list",
        "resources/list",
        "resources/templates/list",
    ] {
        let caps: Vec<_> = seen
            .iter()
            .filter(|(m, _)| *m == method)
            .map(|(_, c)| c)
            .collect();
        assert!(!caps.is_empty(), "missing {method}");
        for cap in caps {
            assert_eq!(
                cap.as_ref().and_then(|c| c.elicitation.as_ref()),
                None,
                "{method} leaked elicitation capability: {cap:?}"
            );
        }
    }
    server.abort();
}
