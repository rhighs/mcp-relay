use std::time::{Duration, Instant};

use rmcp::RoleClient;
use rmcp::model::{
    ArgumentInfo, CallToolRequestParams, CallToolResponse, ClientCapabilities,
    CompleteRequestParams, ContentBlock, ErrorCode, GetPromptRequestParams,
    ProgressNotificationParam, ReadResourceRequestParams, Reference,
};
use rmcp::service::RunningService;
use tokio::sync::mpsc;

use crate::support::{
    DOCUMENT, Downstream, Relay, WRAPPED_DOCUMENT, downstream, embedded_uri, rpc_error, text_of,
    tool_call,
};

const WRAPPED_MISSING: &str = "mcp-relay://stdio/?uri=fixture%3A%2F%2Fmissing";

async fn start_stdio(args: &[&str]) -> Relay {
    let mut relay = Relay::with_stdio_args(args).await;
    relay.start().await;
    relay
}

async fn assert_catalogues(client: &RunningService<RoleClient, Downstream>, version: &str) {
    assert_eq!(
        client
            .list_all_tools()
            .await
            .expect("tools catalogue succeeds")
            .len(),
        8,
        "{version}"
    );
    assert_eq!(
        client
            .list_all_prompts()
            .await
            .expect("prompts catalogue succeeds")
            .len(),
        1
    );
    assert_eq!(
        client
            .list_all_resources()
            .await
            .expect("resources catalogue succeeds")
            .len(),
        1
    );
    assert_eq!(
        client
            .list_all_resource_templates()
            .await
            .expect("resource templates catalogue succeeds")
            .len(),
        1
    );
}

async fn assert_echo_and_links(client: &RunningService<RoleClient, Downstream>, version: &str) {
    let echoed = client
        .call_tool(tool_call(
            "stdio__echo",
            serde_json::json!({"text": version}),
        ))
        .await
        .expect("echo tool call succeeds");
    assert_eq!(text_of(&echoed), version);

    let linked = client
        .call_tool(CallToolRequestParams::new("stdio__link"))
        .await
        .expect("link tool call succeeds");
    let ContentBlock::ResourceLink(link) = &linked.content[0] else {
        panic!("expected a resource link");
    };
    assert_eq!(link.uri, WRAPPED_DOCUMENT);
    assert_eq!(embedded_uri(&linked.content[1]), WRAPPED_DOCUMENT);

    let read = client
        .read_resource(ReadResourceRequestParams::new(&link.uri))
        .await
        .expect("linked resource read succeeds");
    assert!(
        serde_json::to_string(&read)
            .expect("resource response serializes")
            .contains(DOCUMENT)
    );

    let missing = rpc_error(
        client
            .read_resource(ReadResourceRequestParams::new(WRAPPED_MISSING))
            .await,
    );
    assert_eq!(missing.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(
        missing.data.expect("missing resource carries URI data"),
        serde_json::json!({"uri": WRAPPED_MISSING})
    );

    let prompt: GetPromptRequestParams = serde_json::from_value(
        serde_json::json!({"name": "stdio__greet", "arguments": {"name": "Ada"}}),
    )
    .expect("prompt request is valid");
    let prompt = client
        .get_prompt(prompt)
        .await
        .expect("prompt lookup succeeds");
    let ContentBlock::ResourceLink(link) = &prompt.messages[1].content else {
        panic!("expected a prompt resource link");
    };
    assert_eq!(link.uri, WRAPPED_DOCUMENT);
}

async fn assert_progress(
    client: &RunningService<RoleClient, Downstream>,
    progress: &mut mpsc::UnboundedReceiver<ProgressNotificationParam>,
    version: &str,
) {
    let done = client
        .call_tool(CallToolRequestParams::new("stdio__progress"))
        .await
        .expect("progress tool call succeeds");
    assert_eq!(text_of(&done), "progress done");

    let mut steps = Vec::new();
    while let Ok(update) = progress.try_recv() {
        steps.push(update.progress);
    }

    assert_eq!(steps.len(), 3, "{version}: {steps:?}");
    assert!(steps.windows(2).all(|pair| pair[0] < pair[1]), "{steps:?}");
}

async fn assert_completion(client: &RunningService<RoleClient, Downstream>, version: &str) {
    let completed = client
        .complete(CompleteRequestParams::new(
            Reference::for_prompt("stdio__greet"),
            ArgumentInfo::new("name", "a"),
        ))
        .await
        .expect("completion call succeeds");

    if version == "2024-11-05" {
        assert!(completed.completion.values.is_empty());
    } else {
        assert_eq!(completed.completion.values, ["alice"]);
    }
}

async fn assert_cancellation(
    client: &RunningService<RoleClient, Downstream>,
    relay: &Relay,
    version: &str,
) {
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
}

async fn assert_raw_wire_result(relay: &Relay, version: &str) {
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
        .expect("raw wire post reaches relay")
        .json()
        .await
        .expect("raw wire post returns JSON");

    assert_eq!(raw["result"]["resultType"], "complete", "{version}: {raw}");
}

#[tokio::test]
async fn every_legacy_revision_maps_to_the_latest_surface() {
    for version in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
        let relay = start_stdio(&["--max-protocol", version]).await;
        let (handler, mut progress) = downstream(ClientCapabilities::default());
        let client = relay.client_with(handler).await;

        assert_catalogues(&client, version).await;
        assert_echo_and_links(&client, version).await;
        assert_progress(&client, &mut progress, version).await;
        assert_completion(&client, version).await;
        assert_cancellation(&client, &relay, version).await;
        assert_raw_wire_result(&relay, version).await;

        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn rich_tool_metadata_survives() {
    let relay = start_stdio(&["--max-protocol", "2025-11-25"]).await;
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

#[tokio::test]
async fn strict_initialize_only_stdio_upstreams_connect_and_elicit() {
    for flag in ["--strict-initialize", "--strict-initialize-error"] {
        let relay = start_stdio(&[flag]).await;
        let client = relay.client_with(Downstream::eliciting()).await;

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
