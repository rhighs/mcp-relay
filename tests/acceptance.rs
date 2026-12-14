mod support;

#[path = "acceptance/oauth.rs"]
mod oauth;

#[path = "acceptance/lifecycle.rs"]
mod lifecycle;

#[path = "acceptance/cache.rs"]
mod cache;

#[cfg(unix)]
#[path = "acceptance/service.rs"]
mod service;

#[cfg(windows)]
#[path = "acceptance/service_windows.rs"]
mod service;

#[path = "acceptance/gateway.rs"]
mod gateway;

#[path = "acceptance/protocol.rs"]
mod protocol;

#[path = "acceptance/legacy.rs"]
mod legacy;

#[path = "acceptance/legacy_edges.rs"]
mod legacy_edges;

#[path = "acceptance/run.rs"]
mod run;

#[path = "acceptance/run_edges.rs"]
mod run_edges;

use std::time::{Duration, Instant};

use rmcp::model::{CallToolRequestParams, GetPromptRequestParams, ReadResourceRequestParams};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use support::Relay;

#[tokio::test]
async fn aggregates_real_http_and_stdio_with_colliding_names_and_pagination() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = StreamableHttpService::new(
        || Ok(support::fixture::Fixture),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default().with_json_response(true),
    );
    let router = axum::Router::new().nest_service("/mcp", service);
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut relay = Relay::new().await;
    relay.add_http("http", &format!("http://{address}/mcp"));
    relay.success(&[
        "add",
        "stdio",
        "--command",
        Relay::fixture_path().to_str().unwrap(),
    ]);
    relay.start().await;
    let client = relay.client().await;
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(
        tools.len(),
        16,
        "both paginated upstreams must be fully enumerated"
    );
    for name in [
        "http__echo",
        "stdio__echo",
        "http__failure",
        "stdio__failure",
    ] {
        assert!(tools.iter().any(|tool| tool.name == name), "missing {name}");
    }
    for name in ["http__echo", "stdio__echo"] {
        let mut request = CallToolRequestParams::new(name);
        request.arguments =
            Some(serde_json::from_value(serde_json::json!({"text":"round trip"})).unwrap());
        let response = client.call_tool(request).await.unwrap();
        assert!(
            serde_json::to_string(&response)
                .unwrap()
                .contains("round trip")
        );
    }
    let failed = client
        .call_tool(CallToolRequestParams::new("stdio__failure"))
        .await
        .unwrap();
    assert_eq!(
        failed.is_error,
        Some(true),
        "tool failures must retain MCP semantics"
    );
    assert!(
        client
            .call_tool(CallToolRequestParams::new("missing__echo"))
            .await
            .is_err()
    );
    let prompts = client.list_all_prompts().await.unwrap();
    assert_eq!(prompts.len(), 2);
    let prompt: GetPromptRequestParams =
        serde_json::from_value(serde_json::json!({"name":"http__greet"})).unwrap();
    assert!(!client.get_prompt(prompt).await.unwrap().messages.is_empty());
    let resources = client.list_all_resources().await.unwrap();
    assert_eq!(resources.len(), 2);
    let resource = client
        .read_resource(ReadResourceRequestParams::new(&resources[0].uri))
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&resource)
            .unwrap()
            .contains("fixture document")
    );
    client.cancel().await.unwrap();
    relay.stop();
    relay.start().await;
    let client = relay.client().await;
    assert_eq!(
        client.list_all_tools().await.unwrap().len(),
        16,
        "restart must preserve server config and vault access"
    );
    client.cancel().await.unwrap();
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn rejects_unauthorized_browser_and_rebinding_requests() {
    let mut relay = Relay::new().await;
    relay.start().await;
    let http = reqwest::Client::new();
    let url = relay.endpoint.replace("/mcp", "/health");
    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    assert_eq!(
        http.get(&url)
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.get(&url)
            .bearer_auth(&relay.token)
            .header("Origin", "https://attacker.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        http.get(&url)
            .bearer_auth(&relay.token)
            .header("Host", "attacker.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        http.get(&url)
            .bearer_auth(&relay.token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let output = relay
        .command()
        .args(["auth", "logout", "relay-access"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "logout must not delete the local gateway token"
    );
    relay.success(&["status"]);
}

#[tokio::test]
async fn bounds_concurrency_times_out_without_replaying_and_recovers() {
    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "stdio",
        "--command",
        Relay::fixture_path().to_str().unwrap(),
    ]);
    relay.start().await;
    let client = relay.client().await;
    client.list_all_tools().await.unwrap();
    let peer = client.peer().clone();
    let first = tokio::spawn(async move {
        peer.call_tool(CallToolRequestParams::new("stdio__slow"))
            .await
    });
    let peer = client.peer().clone();
    let second = tokio::spawn(async move {
        peer.call_tool(CallToolRequestParams::new("stdio__slow"))
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let started = Instant::now();
    assert!(
        client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await
            .is_err(),
        "overload must be rejected rather than queued"
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(first.await.unwrap().is_err());
    assert!(second.await.unwrap().is_err());
    assert!(
        client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await
            .is_ok(),
        "timeouts must release permits"
    );
    client.cancel().await.unwrap();
}
