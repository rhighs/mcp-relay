use rmcp::model::{CallToolRequestParams, ErrorCode, ReadResourceRequestParams};

use crate::support::{INVALID_MESSAGE, Relay, rpc_error, tool_call};

fn echo(arguments: serde_json::Value) -> CallToolRequestParams {
    tool_call("stdio__echo", arguments)
}

#[tokio::test]
async fn upstream_errors_keep_their_code_and_relay_errors_carry_a_kind() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let client = relay.client().await;

    let error = rpc_error(
        client
            .call_tool(echo(serde_json::json!({"invalid": true})))
            .await,
    );
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    let clean: String = INVALID_MESSAGE
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    assert!(error.message.starts_with(&clean), "{}", error.message);
    assert_eq!(error.message.chars().count(), 512);
    assert!(error.data.is_none(), "upstream error data must be dropped");

    let internal = rpc_error(
        client
            .call_tool(echo(serde_json::json!({"code": -32603})))
            .await,
    );
    assert_eq!(internal.code, ErrorCode::INTERNAL_ERROR);
    assert_eq!(internal.message, "fixture error");

    let unknown = rpc_error(
        client
            .call_tool(CallToolRequestParams::new("missing__echo"))
            .await,
    );
    assert_eq!(unknown.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(unknown.data.unwrap()["relay"], "unknown_upstream");

    let slow = rpc_error(
        client
            .call_tool(CallToolRequestParams::new("stdio__slow"))
            .await,
    );
    assert_eq!(slow.data.unwrap()["relay"], "timeout");

    let log = std::fs::read_to_string(relay.directory.path().join("daemon.log")).unwrap();
    assert!(!log.contains("fixture rejected"));
    assert!(!log.contains("fixture-private-data"));
    assert!(!log.contains("fixture error"));

    client.cancel().await.unwrap();
}

#[tokio::test]
async fn hop_level_upstream_codes_become_relay_errors_and_normative_data_survives() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let client = relay.client().await;

    for (code, tag) in [
        (-32022, "unsupported"),
        (-32021, "unsupported"),
        (-32020, "unavailable"),
    ] {
        let error = rpc_error(
            client
                .call_tool(echo(serde_json::json!({"code": code, "data": {"x": 1}})))
                .await,
        );
        assert_eq!(error.code, ErrorCode::INTERNAL_ERROR, "{code}");
        assert_eq!(error.data.unwrap(), serde_json::json!({"relay": tag}));
    }

    let elicitations = serde_json::json!([{"mode": "url", "url": "https://example.test/a"}]);
    let error = rpc_error(
        client
            .call_tool(echo(serde_json::json!({
                "code": -32042,
                "data": {"elicitations": elicitations, "private": "fixture"}
            })))
            .await,
    );
    assert_eq!(error.code, ErrorCode(-32042));
    assert_eq!(
        error.data.unwrap(),
        serde_json::json!({"elicitations": elicitations})
    );

    let error = rpc_error(
        client
            .call_tool(echo(serde_json::json!({
                "code": -32002,
                "data": {"uri": "fixture://gone", "private": "fixture"}
            })))
            .await,
    );
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(
        error.data.unwrap(),
        serde_json::json!({"uri": "mcp-relay://stdio/?uri=fixture%3A%2F%2Fgone"})
    );

    let missing_uri = "mcp-relay://stdio/?uri=fixture%3A%2F%2Fmissing";
    let error = rpc_error(
        client
            .read_resource(ReadResourceRequestParams::new(missing_uri))
            .await,
    );
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(error.data.unwrap(), serde_json::json!({"uri": missing_uri}));

    let error = rpc_error(
        client
            .call_tool(echo(
                serde_json::json!({"code": -32000, "data": {"private": "fixture"}}),
            ))
            .await,
    );
    assert!(error.data.is_none());

    client.cancel().await.unwrap();
}
