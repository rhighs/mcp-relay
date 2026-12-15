use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ClientCapabilities, ContentBlock, ErrorCode,
    PaginatedRequestParams, RequestMetaObject, ServerCapabilities, ServerConfig,
};

use crate::support::{
    Downstream, Fixture, HttpUpstream, Relay, WRAPPED_DOCUMENT, downstream, rpc_error, text_of,
    tool_call,
};

#[derive(Clone)]
struct PromptOnly;

impl ServerHandler for PromptOnly {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_prompts().build())
    }
}

fn json_body(response: &rmcp::model::CallToolResult) -> serde_json::Value {
    serde_json::from_str(text_of(response)).expect("meta-tool returns JSON text")
}

fn scoped(upstream: &str) -> Option<PaginatedRequestParams> {
    let mut meta = RequestMetaObject::new();
    meta.insert("dev.mcp-relay/upstream".into(), upstream.into());
    let mut request = PaginatedRequestParams::default();
    request.meta = Some(meta);
    Some(request)
}

#[tokio::test]
async fn progressive_mode_exposes_search_tools_and_execute_tool_end_to_end() {
    let upstream = HttpUpstream::start(|| Ok(Fixture)).await;
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("http", upstream.endpoint());
    relay.add_http("dead", &format!("http://{dead_addr}/mcp"));
    relay.success(&["config", "set", "disclosure", "progressive"]);
    assert!(
        String::from_utf8_lossy(&relay.success(&["config", "show"]).stdout)
            .contains("disclosure = \"progressive\"")
    );
    relay.start().await;

    let (handler, mut progress) = downstream(ClientCapabilities::default());
    let client = relay.client_with(handler).await;
    assert!(
        client
            .peer_info()
            .unwrap()
            .instructions
            .as_deref()
            .unwrap_or_default()
            .contains("search_tools")
    );

    let listed = client.list_all_tools().await.unwrap();
    let mut meta_names: Vec<_> = listed.iter().map(|tool| tool.name.to_string()).collect();
    meta_names.sort();
    assert_eq!(meta_names, ["execute_tool", "search_tools"]);

    let searched = json_body(
        &client
            .call_tool(tool_call(
                "search_tools",
                serde_json::json!({"query": "echo"}),
            ))
            .await
            .unwrap(),
    );
    assert_eq!(searched["total"], 2);
    assert_eq!(searched["unavailable_servers"], serde_json::json!(["dead"]));
    assert!(searched["tools"][0].get("inputSchema").is_none());
    assert_eq!(searched["tools"][0]["signature"], "text");
    let server_names: Vec<_> = searched["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(server_names, ["dead", "http", "stdio"]);

    let page = json_body(
        &client
            .call_tool(tool_call(
                "search_tools",
                serde_json::json!({"server": "stdio", "limit": 3, "offset": 0}),
            ))
            .await
            .unwrap(),
    );
    assert_eq!(page["total"], 9);
    assert_eq!(page["returned"], 3);
    assert_eq!(page["has_more"], true);

    let inspected = json_body(
        &client
            .call_tool(tool_call(
                "search_tools",
                serde_json::json!({"server": "stdio", "tools": ["echo", "stdio__link"]}),
            ))
            .await
            .unwrap(),
    );
    let inspected_tools = inspected["tools"].as_array().unwrap();
    assert_eq!(inspected_tools.len(), 2);
    assert_eq!(inspected_tools[0]["name"], "echo");
    assert_eq!(
        inspected_tools[0]["inputSchema"]["required"],
        serde_json::json!(["text"])
    );
    assert_eq!(inspected_tools[1]["name"], "link");

    let typo = rpc_error(
        client
            .call_tool(tool_call(
                "search_tools",
                serde_json::json!({"server": "stdio", "tool": "ech"}),
            ))
            .await,
    );
    assert_eq!(typo.code, ErrorCode::INVALID_PARAMS);
    assert!(typo.message.contains("did you mean echo?"));

    let echoed = client
        .call_tool(tool_call(
            "execute_tool",
            serde_json::json!({"tool": "http__echo", "arguments": {"text": "via-prefixed"}}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&echoed), "via-prefixed");

    let failed = client
        .call_tool(tool_call(
            "execute_tool",
            serde_json::json!({"server": "stdio", "tool": "failure"}),
        ))
        .await
        .unwrap();
    assert_eq!(failed.is_error, Some(true));

    let linked = client
        .call_tool(tool_call(
            "execute_tool",
            serde_json::json!({"server": "stdio", "tool": "link"}),
        ))
        .await
        .unwrap();
    let ContentBlock::ResourceLink(link) = &linked.content[0] else {
        panic!("expected rewritten resource link");
    };
    assert_eq!(link.uri, WRAPPED_DOCUMENT);

    let progressed = client
        .call_tool(tool_call(
            "execute_tool",
            serde_json::json!({"server": "stdio", "tool": "progress"}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&progressed), "progress done");
    let mut updates = Vec::new();
    while let Ok(update) = progress.try_recv() {
        updates.push(update);
    }
    assert_eq!(updates.len(), 3);
    client.cancel().await.unwrap();

    let eliciting = relay.client_with(Downstream::eliciting()).await;
    let CallToolResponse::InputRequired(required) = eliciting
        .call_tool_once(tool_call(
            "execute_tool",
            serde_json::json!({"server": "stdio", "tool": "ask"}),
        ))
        .await
        .unwrap()
    else {
        panic!("expected input_required via execute_tool");
    };
    let mut retry = tool_call(
        "execute_tool",
        serde_json::json!({"server": "stdio", "tool": "ask"}),
    );
    retry.request_state = required.request_state;
    retry.input_responses = Some(
        serde_json::from_value(
            serde_json::json!({"confirm": {"action": "accept", "content": {"ok": true}}}),
        )
        .unwrap(),
    );
    let CallToolResponse::Complete(resumed) = eliciting.call_tool_once(retry).await.unwrap() else {
        panic!("expected resumed result via execute_tool");
    };
    assert!(text_of(&resumed).starts_with("mirrored:"));
    eliciting.cancel().await.unwrap();
}

#[tokio::test]
async fn progressive_config_toggles_custom_names_helpers_pins_hybrid_and_disabled_servers() {
    let upstream = HttpUpstream::start(|| Ok(Fixture)).await;
    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("http", upstream.endpoint());
    relay.add_http("paused", "https://example.com/mcp");
    relay.success(&["config", "set", "disclosure", "progressive"]);
    relay.success(&["config", "set", "progressive.search_tool", "find_tools"]);
    relay.success(&["config", "set", "progressive.execute_tool", "run_tool"]);
    relay.success(&["config", "set", "progressive.expose_list_servers", "true"]);
    relay.success(&["config", "set", "progressive.expose_describe_tool", "true"]);
    relay.success(&["config", "set", "progressive.allow_direct_calls", "false"]);
    relay.success(&["config", "set", "progressive.pinned_tools", "stdio__echo"]);
    relay.success(&["config", "set", "upstreams.http.disclosure", "flat"]);
    relay.success(&["config", "set", "upstreams.paused.enabled", "false"]);
    relay.start().await;

    let client = relay.client().await;
    client
        .peer()
        .set_response_cache_config(rmcp::ClientCacheConfig::disabled())
        .await;

    let tools = client.list_all_tools().await.unwrap();
    let names: Vec<_> = tools.iter().map(|tool| tool.name.to_string()).collect();
    for expected in [
        "find_tools",
        "run_tool",
        "list_servers",
        "describe_tool",
        "stdio__echo",
        "http__echo",
        "http__link",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing {expected} in {names:?}"
        );
    }
    assert!(!names.iter().any(|name| name == "stdio__link"));

    let servers = json_body(
        &client
            .call_tool(CallToolRequestParams::new("list_servers"))
            .await
            .unwrap(),
    );
    let server_names: Vec<_> = servers["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(server_names, ["http", "stdio"]);

    let described = json_body(
        &client
            .call_tool(tool_call(
                "describe_tool",
                serde_json::json!({"server": "stdio", "tool": "link"}),
            ))
            .await
            .unwrap(),
    );
    assert_eq!(described["tools"][0]["name"], "link");

    let blocked = rpc_error(
        client
            .call_tool(CallToolRequestParams::new("stdio__link"))
            .await,
    );
    assert_eq!(blocked.code, ErrorCode::INVALID_PARAMS);
    assert!(blocked.message.contains("run_tool"));

    let pinned_ok = client
        .call_tool(tool_call("stdio__echo", serde_json::json!({"text": "pin"})))
        .await
        .unwrap();
    assert_eq!(text_of(&pinned_ok), "pin");

    let via_custom = client
        .call_tool(tool_call(
            "run_tool",
            serde_json::json!({"server": "stdio", "tool": "echo", "arguments": {"text": "custom"}}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&via_custom), "custom");
    client.cancel().await.unwrap();

    let run_call = relay.success(&["run", "stdio", "call", "echo", "--text", "cli-ok"]);
    assert_eq!(String::from_utf8_lossy(&run_call.stdout), "cli-ok\n");

    let disabled_run = relay
        .command()
        .args(["run", "paused", "tools"])
        .output()
        .unwrap();
    assert!(!disabled_run.status.success());
    assert!(String::from_utf8_lossy(&disabled_run.stderr).contains("disabled"));

    let doctor = tokio::process::Command::from(relay.command())
        .arg("doctor")
        .output()
        .await
        .unwrap();
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("disabled (skipped)"));
}

#[tokio::test]
async fn auth_status_doctor_diagnostics_client_configs_and_prompt_only_servers_work() {
    let prompt_only = HttpUpstream::start(|| Ok(PromptOnly)).await;
    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("prompts", prompt_only.endpoint());
    relay.success(&[
        "add",
        "oauth-missing",
        "--url",
        "https://example.com/mcp",
        "--auth",
        "oauth",
    ]);
    relay.success(&[
        "add",
        "bearer-missing",
        "--url",
        "https://example.com/mcp",
        "--auth",
        "bearer",
    ]);
    relay.start().await;

    let client = relay.client().await;
    let prompt_tools = client.list_tools(scoped("prompts")).await.unwrap().tools;
    assert!(prompt_tools.is_empty());
    client.cancel().await.unwrap();

    let status = relay.success(&["auth", "status"]);
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(status_out.contains("oauth-missing"));
    assert!(status_out.contains("not logged in"));
    assert!(status_out.contains("bearer-missing"));
    assert!(status_out.contains("missing bearer token"));

    let doctor = tokio::process::Command::from(relay.command())
        .arg("doctor")
        .output()
        .await
        .unwrap();
    assert!(!doctor.status.success());
    let doctor_err = String::from_utf8_lossy(&doctor.stderr);
    assert!(
        doctor_err.contains("mcp-relay auth login oauth-missing"),
        "{doctor_err}"
    );
    assert!(
        doctor_err.contains("mcp-relay auth set bearer-missing"),
        "{doctor_err}"
    );

    for (client_flag, expected) in [
        ("codex", "[mcp_servers.relay]"),
        ("claude", "claude mcp add --transport http relay"),
        ("claude-desktop", "\"stdio\""),
        ("agy", "\"serverUrl\""),
        ("opencode", "\"type\": \"remote\""),
    ] {
        let output = relay.success(&["client-config", "--client", client_flag]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(expected), "{client_flag}: {stdout}");
        assert!(
            !stdout.contains(&relay.token),
            "{client_flag} leaked relay token"
        );
    }
}
