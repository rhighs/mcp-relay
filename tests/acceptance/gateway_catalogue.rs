use std::time::{Duration, Instant};

use rmcp::model::{CallToolRequestParams, ErrorCode, PaginatedRequestParams, RequestMetaObject};

use crate::support::{Relay, rpc_error, text_of, tool_call};

struct HangingUpstream {
    endpoint: String,
    server: tokio::task::JoinHandle<()>,
}

impl HangingUpstream {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback port is available");
        let address = listener.local_addr().expect("listener has an address");

        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });

        Self {
            endpoint: format!("http://{address}/mcp"),
            server,
        }
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

impl Drop for HangingUpstream {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn scoped(upstream: &str) -> Option<PaginatedRequestParams> {
    let mut meta = RequestMetaObject::new();
    meta.insert("dev.mcp-relay/upstream".into(), upstream.into());

    let mut request = PaginatedRequestParams::default();
    request.meta = Some(meta);

    Some(request)
}

#[tokio::test]
async fn catalogues_fan_out_concurrently_past_hanging_upstreams_and_oversized_names() {
    let first = HangingUpstream::start().await;
    let second = HangingUpstream::start().await;

    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("hang-one", first.endpoint());
    relay.add_http("hang-two", second.endpoint());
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
}

#[tokio::test]
async fn list_requests_scope_to_one_upstream_and_report_its_failure() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);

    let mut relay = Relay::with_stdio_fixture().await;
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
    assert_eq!(client.list_all_prompts().await.unwrap().len(), 1);
    assert_eq!(client.list_all_resources().await.unwrap().len(), 1);
    assert!(
        client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await
            .is_ok()
    );

    client.cancel().await.unwrap();
}

#[tokio::test]
async fn crashed_stdio_upstreams_reconnect_and_their_stderr_is_discarded() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    let client = relay.client().await;

    let first = text_of(
        &client
            .call_tool(tool_call("stdio__echo", serde_json::json!({"pid": true})))
            .await
            .unwrap(),
    )
    .to_owned();

    client
        .call_tool(tool_call(
            "stdio__echo",
            serde_json::json!({"stderr": "fixture-stderr-marker"}),
        ))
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
            .call_tool(tool_call("stdio__echo", serde_json::json!({"pid": true})))
            .await
        {
            break text_of(&response).to_owned();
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
async fn upstreams_slower_to_start_than_the_list_budget_still_connect() {
    let mut relay = Relay::with_stdio_args(&["--start-delay-ms", "3000"]).await;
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
        tokio::time::sleep(Duration::from_millis(50)).await;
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

    let echoed = client
        .call_tool(tool_call(
            "shim__echo",
            serde_json::json!({"value": "through-cmd"}),
        ))
        .await
        .unwrap();
    assert!(
        text_of(&echoed).contains("through-cmd"),
        "{}",
        text_of(&echoed)
    );

    let root = client
        .call_tool(tool_call(
            "shim__echo",
            serde_json::json!({"env": "SYSTEMROOT"}),
        ))
        .await
        .unwrap();
    assert!(!text_of(&root).is_empty());

    let ambient = client
        .call_tool(tool_call(
            "shim__echo",
            serde_json::json!({"env": "AMBIENT_SHOULD_NOT_REACH_UPSTREAM"}),
        ))
        .await
        .unwrap();
    assert!(text_of(&ambient).is_empty());

    client.cancel().await.unwrap();
}
