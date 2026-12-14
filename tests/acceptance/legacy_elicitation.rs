use std::io::Write;
use std::process::Stdio;
use std::time::{Duration, Instant};

use rmcp::ServiceError;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientCapabilities, ElicitRequestParams,
    ElicitationCapability, ErrorCode, InputRequest, UrlElicitationCapability,
};

use crate::support::{Downstream, Relay, downstream, text_of, tool_call};

async fn legacy_relay(version: &str) -> Relay {
    let mut relay = Relay::with_stdio_args(&["--max-protocol", version]).await;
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
async fn legacy_elicitation_during_a_call_becomes_input_required() {
    let relay = legacy_relay("2025-06-18").await;
    let client = relay.client_with(Downstream::eliciting()).await;

    let CallToolResponse::InputRequired(required) = client
        .call_tool_once(CallToolRequestParams::new("stdio__legacy-ask"))
        .await
        .unwrap()
    else {
        panic!("expected input_required");
    };
    let state = required.request_state.clone().unwrap();
    assert!(!state.is_empty());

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
    retry.request_state = Some(state);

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
async fn abandoned_legacy_elicitation_cancels_upstream_on_timeout() {
    let relay = legacy_relay("2025-06-18").await;
    let client = relay.client_with(Downstream::eliciting()).await;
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
async fn pre_2026_inline_metadata_never_parks_or_translates_to_input_required() {
    let legacy = legacy_relay("2025-11-25").await;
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
    let inner = legacy_relay("2025-06-18").await;

    let mut outer = Relay::new().await;
    outer.success(&["add", "inner", "--url", &inner.endpoint, "--auth", "bearer"]);
    let mut set = outer
        .command()
        .args(["auth", "set", "inner", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    set.stdin
        .as_mut()
        .unwrap()
        .write_all(inner.token.as_bytes())
        .unwrap();
    drop(set.stdin.take());
    assert!(set.wait().unwrap().success());
    outer.start().await;

    let client = outer.client_with(Downstream::eliciting()).await;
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
