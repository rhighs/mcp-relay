use rmcp::model::{CallToolRequestParams, GetPromptRequestParams, ReadResourceRequestParams};

use crate::support::{Fixture, HttpUpstream, Relay, tool_call};

#[tokio::test]
async fn aggregates_real_http_and_stdio_with_colliding_names_and_pagination() {
    let upstream = HttpUpstream::start(|| Ok(Fixture)).await;
    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("http", upstream.endpoint());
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
        let response = client
            .call_tool(tool_call(name, serde_json::json!({"text": "round trip"})))
            .await
            .unwrap();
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
        serde_json::from_value(serde_json::json!({"name": "http__greet"})).unwrap();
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
}
