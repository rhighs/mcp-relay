use rmcp::model::RequestMetaObject;

use crate::support::{Relay, text_of, tool_call};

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
