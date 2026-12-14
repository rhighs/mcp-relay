use std::time::{Duration, Instant};

use rmcp::model::{
    CallToolRequestParams, ErrorCode, PaginatedRequestParams, ReadResourceRequestParams,
    RequestMetaObject,
};
use rmcp::{ErrorData, ServiceError};

use crate::support::{Relay, fixture::INVALID_MESSAGE};

fn echo(arguments: serde_json::Value) -> CallToolRequestParams {
    let mut request = CallToolRequestParams::new("stdio__echo");
    request.arguments = Some(serde_json::from_value(arguments).expect("arguments are an object"));
    request
}

fn rpc_error(result: Result<impl std::fmt::Debug, ServiceError>) -> ErrorData {
    match result {
        Err(ServiceError::McpError(error)) => error,
        other => panic!("expected a JSON-RPC error, got {other:?}"),
    }
}

fn scoped(upstream: &str) -> Option<PaginatedRequestParams> {
    let mut meta = RequestMetaObject::new();
    meta.insert("dev.mcp-relay/upstream".into(), upstream.into());
    let mut request = PaginatedRequestParams::default();
    request.meta = Some(meta);
    Some(request)
}

async fn hanging_upstream() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback port is available");
    let address = listener.local_addr().expect("listener has an address");
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    (format!("http://{address}/mcp"), task)
}

#[tokio::test]
async fn upstream_errors_keep_their_code_and_relay_errors_carry_a_kind() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let client = relay.client().await;
    let error = rpc_error(
        client
            .call_tool(echo(serde_json::json!({"invalid":true})))
            .await,
    );
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    let clean: String = INVALID_MESSAGE
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    assert!(error.message.starts_with(&clean), "{}", error.message);
    assert_eq!(error.message.chars().count(), 512);
    assert!(error.data.is_none(), "upstream error data must be dropped");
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
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn catalogues_fan_out_concurrently_past_hanging_upstreams_and_oversized_names() {
    let mut relay = Relay::with_stdio_fixture().await;
    let (first, first_task) = hanging_upstream().await;
    let (second, second_task) = hanging_upstream().await;
    relay.add_http("hang-one", &first);
    relay.add_http("hang-two", &second);
    relay.start().await;
    let client = relay.client().await;
    let started = Instant::now();
    let tools = client.list_all_tools().await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(4));
    let mut names: Vec<_> = tools.iter().map(|tool| tool.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "stdio__ask",
            "stdio__echo",
            "stdio__failure",
            "stdio__legacy-ask",
            "stdio__link",
            "stdio__progress",
            "stdio__rich",
            "stdio__slow"
        ],
        "the over-long tool is skipped and the hanging upstreams are omitted"
    );
    client.cancel().await.unwrap();
    first_task.abort();
    second_task.abort();
}

#[tokio::test]
async fn list_requests_scope_to_one_upstream_and_report_its_failure() {
    let mut relay = Relay::with_stdio_fixture().await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            drop(stream);
        }
    });
    relay.add_http("dead", &format!("http://{address}/mcp"));
    relay.start().await;
    let client = relay.client().await;
    client
        .peer()
        .set_response_cache_config(rmcp::ClientCacheConfig::disabled())
        .await;
    let tools = client.list_tools(scoped("stdio")).await.unwrap().tools;
    assert_eq!(tools.len(), 8);
    assert!(tools.iter().all(|tool| tool.name.starts_with("stdio__")));
    let prompts = client.list_prompts(scoped("stdio")).await.unwrap().prompts;
    assert_eq!(prompts.len(), 1);
    let resources = client.list_resources(scoped("stdio")).await.unwrap();
    assert_eq!(resources.resources.len(), 1);
    let dead = rpc_error(client.list_tools(scoped("dead")).await);
    assert_eq!(dead.data.unwrap()["relay"], "unavailable");
    let unknown = rpc_error(client.list_tools(scoped("missing")).await);
    assert_eq!(unknown.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(unknown.data.unwrap()["relay"], "unknown_upstream");
    assert_eq!(client.list_all_tools().await.unwrap().len(), 8);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn upstreams_see_the_relay_identity_and_never_the_downstream_lifecycle_meta() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let client = relay.client().await;
    let mut request = echo(serde_json::json!({"meta":true}));
    let mut meta = RequestMetaObject::new();
    meta.insert("dev.example/trace".into(), "trace-1".into());
    meta.insert("dev.mcp-relay/upstream".into(), "stdio".into());
    request.meta = Some(meta);
    let response = client.call_tool(request).await.unwrap();
    let seen: serde_json::Value =
        serde_json::from_str(&response.content[0].as_text().unwrap().text).unwrap();
    assert_eq!(seen["dev.example/trace"], "trace-1");
    assert!(seen.get("dev.mcp-relay/upstream").is_none());
    let identity = &seen["io.modelcontextprotocol/clientInfo"];
    assert_eq!(identity["name"], "mcp-relay");
    assert_eq!(identity["version"], env!("CARGO_PKG_VERSION"));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn crashed_stdio_upstreams_reconnect_and_their_stderr_is_discarded() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let client = relay.client().await;
    let pid =
        |response: rmcp::model::CallToolResult| response.content[0].as_text().unwrap().text.clone();
    let first = pid(client
        .call_tool(echo(serde_json::json!({"pid":true})))
        .await
        .unwrap());
    client
        .call_tool(echo(serde_json::json!({"stderr":"fixture-stderr-marker"})))
        .await
        .unwrap();
    let status = if cfg!(windows) {
        std::process::Command::new("taskkill")
            .args(["/F", "/PID", &first])
            .status()
    } else {
        std::process::Command::new("kill")
            .args(["-9", &first])
            .status()
    }
    .unwrap();
    assert!(status.success());
    let started = Instant::now();
    let second = loop {
        if let Ok(response) = client
            .call_tool(echo(serde_json::json!({"pid":true})))
            .await
        {
            break pid(response);
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a closed upstream must reconnect"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_ne!(first, second);
    let log = std::fs::read_to_string(relay.directory.path().join("daemon.log")).unwrap();
    assert!(!log.contains("fixture-stderr-marker"));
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

#[tokio::test]
async fn upstreams_slower_to_start_than_the_list_budget_still_connect() {
    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "stdio",
        "--command",
        Relay::fixture_path().to_str().unwrap(),
        "--",
        "--start-delay-ms",
        "3000",
    ]);
    relay.start().await;
    let client = relay.client().await;
    client
        .peer()
        .set_response_cache_config(rmcp::ClientCacheConfig::disabled())
        .await;
    assert!(client.list_all_tools().await.unwrap().is_empty());
    let started = Instant::now();
    loop {
        if client.list_all_tools().await.unwrap().len() == 8 {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a slow cold start must finish in the background"
        );
    }
    client.cancel().await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn stdio_cmd_shim_resolves_through_pathext() {
    let shim = tempfile::tempdir().unwrap();
    std::fs::write(
        shim.path().join("fixture.cmd"),
        format!("@\"{}\" %*\r\n", Relay::fixture_path().display()),
    )
    .unwrap();
    let mut relay = Relay::new().await;
    relay.success(&["add", "shim", "--command", "fixture"]);
    let path = std::env::join_paths(
        std::iter::once(shim.path().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    relay.env.push(("PATH", path));
    relay.start().await;
    let client = relay.client().await;
    let call = |arguments: serde_json::Value| {
        let mut request = CallToolRequestParams::new("shim__echo");
        request.arguments = Some(serde_json::from_value(arguments).unwrap());
        request
    };
    let text =
        |response: rmcp::model::CallToolResult| response.content[0].as_text().unwrap().text.clone();
    let echoed = text(
        client
            .call_tool(call(serde_json::json!({"value":"through-cmd"})))
            .await
            .unwrap(),
    );
    assert!(echoed.contains("through-cmd"), "{echoed}");
    let root = text(
        client
            .call_tool(call(serde_json::json!({"env":"SYSTEMROOT"})))
            .await
            .unwrap(),
    );
    assert!(!root.is_empty());
    let ambient = text(
        client
            .call_tool(call(
                serde_json::json!({"env":"AMBIENT_SHOULD_NOT_REACH_UPSTREAM"}),
            ))
            .await
            .unwrap(),
    );
    assert!(ambient.is_empty());
    client.cancel().await.unwrap();
}
