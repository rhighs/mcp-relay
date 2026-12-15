use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::model::{CallToolRequestParams, ClientConfig, ErrorCode};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde_json::json;

use crate::support::{Fixture, HttpUpstream, Relay, rpc_error, text_of, tool_call};

type Client = RunningService<RoleClient, ClientConfig>;

#[derive(Clone)]
struct BearerState {
    accepted: Arc<[String]>,
    seen_auth: Arc<Mutex<Vec<String>>>,
}

struct BearerUpstream {
    endpoint: String,
    seen_auth: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl BearerUpstream {
    async fn start(tokens: &[&str]) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("addr");
        let seen_auth = Arc::new(Mutex::new(Vec::new()));
        let accepted: Arc<[String]> = tokens
            .iter()
            .map(|t| format!("Bearer {t}"))
            .collect::<Vec<_>>()
            .into();
        let state = BearerState {
            accepted,
            seen_auth: Arc::clone(&seen_auth),
        };
        let service = StreamableHttpService::new(
            || Ok(Fixture),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default().with_json_response(true),
        );
        let router = axum::Router::new()
            .nest_service("/mcp", service)
            .layer(middleware::from_fn_with_state(state, require_bearer));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve");
        });
        Self {
            endpoint: format!("http://{address}/mcp"),
            seen_auth,
            server,
        }
    }

    fn last_auth(&self) -> Option<String> {
        self.seen_auth.lock().expect("lock").last().cloned()
    }

    fn auth_count(&self) -> usize {
        self.seen_auth.lock().expect("lock").len()
    }
}

impl Drop for BearerUpstream {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn require_bearer(
    State(state): State<BearerState>,
    request: Request,
    next: Next,
) -> Response {
    let header = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if let Some(auth) = header
        && state.accepted.iter().any(|allowed| allowed == &auth)
    {
        if request.method() == Method::POST {
            state.seen_auth.lock().expect("lock").push(auth);
        }
        return next.run(request).await;
    }
    (StatusCode::UNAUTHORIZED, [("www-authenticate", "Bearer")]).into_response()
}

async fn call_text(client: &Client, tool: &'static str, args: serde_json::Value) -> String {
    text_of(&client.call_tool(tool_call(tool, args)).await.expect("call")).to_owned()
}

async fn call_tag(client: &Client, tool: &'static str, args: serde_json::Value) -> String {
    rpc_error(client.call_tool(tool_call(tool, args)).await)
        .data
        .expect("data")["relay"]
        .as_str()
        .expect("tag")
        .to_owned()
}

async fn list_names(client: &Client) -> Vec<String> {
    let mut names: Vec<_> = client
        .list_all_tools()
        .await
        .expect("list tools")
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    names.sort();
    names
}

async fn fresh_instructions(relay: &Relay) -> String {
    let client = relay.client().await;
    let text = client
        .peer_info()
        .expect("peer info")
        .instructions
        .clone()
        .unwrap_or_default();
    client.cancel().await.expect("cancel");
    text
}

fn process_alive(pid: &str) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", pid])
            .output()
            .expect("kill")
            .status
            .success()
    }
    #[cfg(windows)]
    {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&out.stdout).contains(pid)
    }
}

async fn wait_for_exit(pid: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while process_alive(pid) {
        assert!(Instant::now() < deadline, "idle stdio {pid} did not exit");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

async fn verify_bearer_credential_hot_reload(mut relay: Relay) {
    let upstream = BearerUpstream::start(&["token-one", "token-two"]).await;
    relay.success(&[
        "add",
        "api",
        "--url",
        &upstream.endpoint,
        "--auth",
        "bearer",
    ]);
    relay.start().await;

    let client = relay.uncached_client().await;
    assert_eq!(
        call_tag(&client, "api__echo", json!({"text": "no"})).await,
        "unavailable"
    );
    assert_eq!(upstream.auth_count(), 0);

    relay.set_secret(&["auth", "set", "api", "--stdin"], "token-one\n");
    assert_eq!(
        call_text(&client, "api__echo", json!({"text": "v1"})).await,
        "v1"
    );
    assert_eq!(upstream.last_auth().as_deref(), Some("Bearer token-one"));

    relay.set_secret(&["auth", "set", "api", "--stdin"], "token-two\n");
    assert_eq!(
        call_text(&client, "api__echo", json!({"text": "v2"})).await,
        "v2"
    );
    assert_eq!(upstream.last_auth().as_deref(), Some("Bearer token-two"));

    let hits_before_logout = upstream.auth_count();
    relay.success(&["auth", "logout", "api"]);
    assert_eq!(
        call_tag(&client, "api__echo", json!({"text": "gone"})).await,
        "unavailable"
    );
    assert_eq!(upstream.auth_count(), hits_before_logout);

    relay.set_secret(&["auth", "set", "api", "--stdin"], "token-two\n");
    assert_eq!(
        call_text(&client, "api__echo", json!({"text": "back"})).await,
        "back"
    );
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn live_add_disable_reenable_remove_and_disclosure_toggles_apply_without_restart() {
    let upstream = HttpUpstream::start(|| Ok(Fixture)).await;
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let client = relay.uncached_client().await;
    let initial_info = client
        .peer_info()
        .unwrap()
        .instructions
        .clone()
        .unwrap_or_default();
    assert!(initial_info.contains("upstream__name") && !initial_info.contains("search_tools"));

    let before = list_names(&client).await;
    assert!(before.iter().any(|name| name == "stdio__echo"));
    assert!(!before.iter().any(|name| name == "added__echo"));

    relay.add_http("added", upstream.endpoint());
    assert!(
        list_names(&client)
            .await
            .iter()
            .any(|name| name == "added__echo")
    );
    assert_eq!(
        call_text(&client, "added__echo", json!({"text": "live"})).await,
        "live"
    );

    relay.success(&["config", "set", "upstreams.added.enabled", "false"]);
    assert!(
        !list_names(&client)
            .await
            .iter()
            .any(|name| name == "added__echo")
    );
    assert_eq!(
        call_tag(&client, "added__echo", json!({"text": "off"})).await,
        "unknown_upstream"
    );

    relay.success(&["config", "set", "upstreams.added.enabled", "true"]);
    assert_eq!(
        call_text(&client, "added__echo", json!({"text": "on"})).await,
        "on"
    );

    relay.success(&["remove", "added"]);
    assert_eq!(
        call_tag(&client, "added__echo", json!({"text": "bye"})).await,
        "unknown_upstream"
    );

    for (key, value) in [
        ("disclosure", "progressive"),
        ("progressive.search_tool", "find_tools"),
        ("progressive.execute_tool", "run_tool"),
        ("progressive.expose_list_servers", "true"),
        ("progressive.allow_direct_calls", "false"),
    ] {
        relay.success(&["config", "set", key, value]);
    }

    assert_eq!(
        list_names(&client).await,
        ["find_tools", "list_servers", "run_tool"]
    );
    let blocked = rpc_error(
        client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await,
    );
    assert_eq!(blocked.code, ErrorCode::INVALID_PARAMS);
    assert!(blocked.message.contains("run_tool"));
    assert_eq!(
        call_text(
            &client,
            "run_tool",
            json!({"server": "stdio", "tool": "echo", "arguments": {"text": "prog"}}),
        )
        .await,
        "prog"
    );

    let prog_info = fresh_instructions(&relay).await;
    assert!(
        prog_info.contains("find_tools")
            && prog_info.contains("run_tool")
            && prog_info.contains("list_servers")
    );

    relay.success(&["config", "set", "disclosure", "flat"]);
    let flat_tools = list_names(&client).await;
    assert!(flat_tools.iter().any(|name| name == "stdio__echo"));
    assert!(!flat_tools.iter().any(|name| name == "find_tools"));

    let flat_info = fresh_instructions(&relay).await;
    assert!(flat_info.contains("upstream__name") && !flat_info.contains("find_tools"));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn bearer_credential_set_rotation_and_logout_hot_reload_in_vault_and_file_modes() {
    verify_bearer_credential_hot_reload(Relay::new().await).await;
    verify_bearer_credential_hot_reload(Relay::new_file().await).await;
}

#[tokio::test]
async fn stdio_env_secret_set_and_logout_hot_reload_without_restart() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let client = relay.uncached_client().await;
    assert_eq!(
        call_text(&client, "stdio__echo", json!({"env": "HOT_SECRET"})).await,
        ""
    );
    let pid_before = call_text(&client, "stdio__echo", json!({"pid": true})).await;

    relay.set_secret(
        &["auth", "set", "stdio", "--env", "HOT_SECRET", "--stdin"],
        "secret-one",
    );
    assert_eq!(
        call_text(&client, "stdio__echo", json!({"env": "HOT_SECRET"})).await,
        "secret-one"
    );
    assert_ne!(
        pid_before,
        call_text(&client, "stdio__echo", json!({"pid": true})).await
    );

    relay.success(&["auth", "logout", "stdio"]);
    assert_eq!(
        call_text(&client, "stdio__echo", json!({"env": "HOT_SECRET"})).await,
        ""
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn background_watcher_proactively_evicts_idle_connections_and_handles_invalid_config() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let client = relay.uncached_client().await;
    let pid_initial = call_text(&client, "stdio__echo", json!({"pid": true})).await;
    assert!(process_alive(&pid_initial));

    relay.set_secret(
        &["auth", "set", "stdio", "--env", "BG_SECRET", "--stdin"],
        "v1",
    );
    wait_for_exit(&pid_initial).await;

    let pid_live = call_text(&client, "stdio__echo", json!({"pid": true})).await;
    assert_ne!(pid_initial, pid_live);

    let config_path = relay.directory.path().join("config.toml");
    let valid_config = std::fs::read_to_string(&config_path).unwrap();
    std::fs::write(&config_path, "invalid = [broken").unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert_eq!(
        pid_live,
        call_text(&client, "stdio__echo", json!({"pid": true})).await
    );

    std::fs::write(&config_path, valid_config).unwrap();
    relay.success(&["config", "set", "disclosure", "progressive"]);
    assert_eq!(list_names(&client).await, ["execute_tool", "search_tools"]);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn in_flight_call_drains_cleanly_while_disabled_upstream_rejects_new_calls() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let client = relay.uncached_client().await;
    assert_eq!(
        call_text(&client, "stdio__echo", json!({"text": "ok"})).await,
        "ok"
    );

    let peer = client.peer().clone();
    let in_flight = tokio::spawn(async move {
        peer.call_tool(tool_call("stdio__echo", json!({"delay_ms": 700})))
            .await
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    relay.success(&["config", "set", "upstreams.stdio.enabled", "false"]);
    assert_eq!(
        call_tag(&client, "stdio__echo", json!({"text": "new"})).await,
        "unknown_upstream"
    );

    let completed = in_flight.await.unwrap().expect("in-flight call completes");
    assert!(text_of(&completed).contains("delay_ms"));
    client.cancel().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn unix_sighup_reloads_configuration_without_terminating_daemon() {
    let upstream = HttpUpstream::start(|| Ok(Fixture)).await;
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let client = relay.uncached_client().await;
    let pid_before = call_text(&client, "stdio__echo", json!({"pid": true})).await;
    assert!(process_alive(&pid_before));

    relay.success(&["config", "set", "upstreams.stdio.enabled", "false"]);
    relay.add_http("hup", upstream.endpoint());
    relay.sighup();
    wait_for_exit(&pid_before).await;

    relay.success(&["status"]);
    assert_eq!(
        call_text(&client, "hup__echo", json!({"text": "hup"})).await,
        "hup"
    );
    client.cancel().await.unwrap();
}
