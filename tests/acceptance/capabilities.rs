use std::sync::{Arc, Mutex};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientCapabilities, DiscoverResult, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    RequestMetaObject, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceError};

use crate::support::{Downstream, HttpUpstream, Relay, downstream, text_of, tool_call};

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
async fn upstreams_see_the_relay_identity_and_never_the_downstream_lifecycle_meta() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let client = relay.client().await;

    let mut request = tool_call("stdio__echo", serde_json::json!({"meta": true}));
    let mut meta = RequestMetaObject::new();
    meta.insert("dev.example/trace".into(), "trace-1".into());
    meta.insert("dev.mcp-relay/upstream".into(), "stdio".into());
    request.meta = Some(meta);

    let response = client.call_tool(request).await.unwrap();
    let seen: serde_json::Value = serde_json::from_str(text_of(&response)).unwrap();
    assert_eq!(seen["dev.example/trace"], "trace-1");
    assert!(seen.get("dev.mcp-relay/upstream").is_none());

    let identity = &seen["io.modelcontextprotocol/clientInfo"];
    assert_eq!(identity["name"], "mcp-relay");
    assert_eq!(identity["version"], env!("CARGO_PKG_VERSION"));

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
            serde_json::json!({"confirm": {"action": "accept", "content": {"ok": true}}}),
        )
        .unwrap(),
    );
    retry.request_state = required.request_state;

    let CallToolResponse::Complete(result) = client.call_tool_once(retry).await.unwrap() else {
        panic!("expected a final result");
    };
    assert!(text_of(&result).starts_with("mirrored:"));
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

    let meta_call = || tool_call("stdio__echo", serde_json::json!({"meta": true}));

    let client = relay.client().await;
    let response = client.call_tool(meta_call()).await.unwrap();
    let seen: serde_json::Value = serde_json::from_str(text_of(&response)).unwrap();
    assert_eq!(
        seen["io.modelcontextprotocol/clientCapabilities"],
        serde_json::json!({})
    );
    client.cancel().await.unwrap();

    let client = relay.client_with(Downstream::eliciting()).await;
    let response = client.call_tool(meta_call()).await.unwrap();
    let seen: serde_json::Value = serde_json::from_str(text_of(&response)).unwrap();
    assert_eq!(
        seen["io.modelcontextprotocol/clientCapabilities"],
        serde_json::json!({"elicitation": {}})
    );

    client.cancel().await.unwrap();
}

#[tokio::test]
async fn modern_upstreams_never_see_elicitation_on_discover_or_catalogue_lists() {
    let recorder = CapRecorder::default();
    let upstream = HttpUpstream::start({
        let recorder = recorder.clone();
        move || Ok(recorder.clone())
    })
    .await;

    let mut relay = Relay::new().await;
    relay.add_http("modern", upstream.endpoint());
    relay.start().await;

    let client = relay.client_with(Downstream::eliciting()).await;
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
}
