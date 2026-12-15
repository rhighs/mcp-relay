use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rmcp::model::{
    ArgumentInfo, CallToolRequest, CallToolRequestParams, CallToolResponse,
    CancelledNotificationParam, ClientCapabilities, ClientConfig, CompleteRequestParams,
    ContentBlock, ErrorCode, GetPromptRequestParams, Implementation, ProgressNotificationParam,
    ProtocolVersion, ReadResourceRequestParams, Reference, ResourceContents,
};
use rmcp::service::{NotificationContext, PeerRequestOptions, RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt};
use serde_json::json;
use tokio::sync::mpsc;

use crate::support::{
    DOCUMENT, Downstream, Fixture, HttpUpstream, Relay, WRAPPED_DOCUMENT, downstream, embedded_uri,
    rpc_error, text_of, tool_call,
};

#[derive(Clone)]
struct LegacyClient {
    progress: mpsc::UnboundedSender<ProgressNotificationParam>,
}

impl ClientHandler for LegacyClient {
    fn get_info(&self) -> ClientConfig {
        let info = Implementation::new("legacy-stdio-client", "1");
        ClientConfig::new(ClientCapabilities::default(), info)
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let _ = self.progress.send(params);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_bridge(relay: &Relay, args: &[&str]) -> TokioChildProcess {
    let mut cmd = tokio::process::Command::from(relay.command());
    cmd.arg("stdio").args(args);
    TokioChildProcess::builder(cmd)
        .stderr(Stdio::null())
        .spawn()
        .expect("bridge spawns")
        .0
}

fn file_cli(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mcp-relay"));
    cmd.env_remove("MCP_RELAY_VAULT_KEY_FILE")
        .env_remove("MCP_RELAY_VAULT")
        .arg("--home")
        .arg(home)
        .args(args);
    cmd
}

async fn connect_modern<S: ClientHandler>(
    transport: TokioChildProcess,
    handler: S,
) -> RunningService<RoleClient, S> {
    let mode = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    handler
        .serve_with_lifecycle(transport, mode)
        .await
        .expect("client connects")
}

fn link_uri(block: &ContentBlock) -> &str {
    let ContentBlock::ResourceLink(link) = block else {
        panic!("expected resource link");
    };
    &link.uri
}

fn text_contents(contents: &ResourceContents) -> (&str, &str) {
    let ResourceContents::TextResourceContents { uri, text, .. } = contents else {
        panic!("expected text resource contents");
    };
    (uri, text)
}

fn greet_req(name: &str) -> GetPromptRequestParams {
    serde_json::from_value(json!({"name": name, "arguments": {"name": "Ada"}}))
        .expect("valid prompt")
}

fn read_req(uri: &str) -> ReadResourceRequestParams {
    ReadResourceRequestParams::new(uri)
}

fn comp_req(reference: Reference, arg: &str, value: &str) -> CompleteRequestParams {
    CompleteRequestParams::new(reference, ArgumentInfo::new(arg, value))
}

async fn echo<S: ClientHandler>(
    client: &RunningService<RoleClient, S>,
    tool: &'static str,
    text: &str,
) -> String {
    let call = tool_call(tool, json!({"text": text}));
    text_of(&client.call_tool(call).await.expect("echo")).to_owned()
}

async fn complete_values<S: ClientHandler>(
    client: &RunningService<RoleClient, S>,
    reference: Reference,
    arg: &str,
    value: &str,
) -> Vec<String> {
    client
        .complete(comp_req(reference, arg, value))
        .await
        .expect("complete")
        .completion
        .values
}

async fn assert_aggregated<S: ClientHandler>(
    client: &RunningService<RoleClient, S>,
    progress: &mut mpsc::UnboundedReceiver<ProgressNotificationParam>,
    label: &str,
) {
    assert_eq!(client.list_all_tools().await.expect("tools").len(), 8);
    assert_eq!(client.list_all_prompts().await.expect("prompts").len(), 1);
    let resources = client.list_all_resources().await.expect("resources");
    assert_eq!(resources.len(), 1);
    let templates = client
        .list_all_resource_templates()
        .await
        .expect("templates");
    assert_eq!(templates.len(), 1);

    assert_eq!(echo(client, "stdio__echo", label).await, label);
    let linked = client
        .call_tool(CallToolRequestParams::new("stdio__link"))
        .await
        .expect("link");
    assert_eq!(link_uri(&linked.content[0]), WRAPPED_DOCUMENT);
    assert_eq!(embedded_uri(&linked.content[1]), WRAPPED_DOCUMENT);

    let read = client
        .read_resource(read_req(WRAPPED_DOCUMENT))
        .await
        .expect("read");
    assert!(
        serde_json::to_string(&read)
            .expect("json")
            .contains(DOCUMENT)
    );
    let prompt = client
        .get_prompt(greet_req("stdio__greet"))
        .await
        .expect("prompt");
    assert_eq!(
        prompt.messages[0].content.as_text().expect("text").text,
        "Hello Ada"
    );
    assert_eq!(link_uri(&prompt.messages[1].content), WRAPPED_DOCUMENT);

    let p_ref = Reference::for_prompt("stdio__greet");
    assert_eq!(complete_values(client, p_ref, "name", "a").await, ["alice"]);
    let r_ref = Reference::for_resource("mcp-relay://stdio/raw/fixture://items/{id}");
    assert_eq!(complete_values(client, r_ref, "id", "").await, ["1", "2"]);
    assert_progress(client, progress, "stdio__progress").await;
}

async fn assert_progress<S: ClientHandler>(
    client: &RunningService<RoleClient, S>,
    progress: &mut mpsc::UnboundedReceiver<ProgressNotificationParam>,
    tool: &'static str,
) {
    let done = client
        .call_tool(CallToolRequestParams::new(tool))
        .await
        .expect("progress tool");
    assert_eq!(text_of(&done), "progress done");

    let mut updates = Vec::new();
    while let Ok(update) = progress.try_recv() {
        updates.push(update);
    }
    assert_eq!(updates.len(), 3, "{updates:?}");
    assert!(updates.windows(2).all(|p| p[0].progress < p[1].progress));
    let token = &updates[0].progress_token;
    assert!(updates.iter().all(|u| &u.progress_token == token));
}

#[tokio::test]
async fn aggregated_stdio_bridge_works_for_modern_and_legacy_clients() {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;

    let (handler, mut progress) = downstream(ClientCapabilities::default());
    let client = connect_modern(spawn_bridge(&relay, &[]), handler).await;
    let info = client.peer_info().unwrap();
    let text = info.instructions.as_deref().unwrap();
    assert!(text.contains("upstream__name"));
    assert_aggregated(&client, &mut progress, "modern").await;

    let cancel_file = relay.directory.path().join("stdio-cancelled");
    let slow = CallToolRequest::new(tool_call(
        "stdio__slow",
        json!({"cancel_file": cancel_file.to_string_lossy()}),
    ));
    let opts = PeerRequestOptions::no_options();
    let handle = client
        .peer()
        .send_cancellable_request(slow.into(), opts)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let cancel = CancelledNotificationParam::new(Some(handle.id.clone()), Some("stop".into()));
    client.peer().notify_cancelled(cancel).await.unwrap();
    let started = Instant::now();
    while !cancel_file.is_file() {
        assert!(started.elapsed() < Duration::from_secs(2));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _ = handle.await_response().await;
    client.cancel().await.unwrap();

    let eliciting = connect_modern(spawn_bridge(&relay, &[]), Downstream::eliciting()).await;
    let ask = CallToolRequestParams::new("stdio__ask");
    let CallToolResponse::InputRequired(required) =
        eliciting.call_tool_once(ask.clone()).await.unwrap()
    else {
        panic!("expected input_required");
    };
    assert_eq!(required.request_state.as_deref(), Some("mirrored"));
    let mut retry = ask;
    retry.request_state = required.request_state;
    let answers = json!({"confirm": {"action": "accept", "content": {"ok": true}}});
    retry.input_responses = Some(serde_json::from_value(answers).unwrap());
    let CallToolResponse::Complete(resumed) = eliciting.call_tool_once(retry).await.unwrap() else {
        panic!("expected complete response");
    };
    assert!(text_of(&resumed).starts_with("mirrored:"));
    eliciting.cancel().await.unwrap();

    let (tx, mut legacy_progress) = mpsc::unbounded_channel();
    let legacy = LegacyClient { progress: tx }
        .serve_with_lifecycle(spawn_bridge(&relay, &[]), ClientLifecycleMode::Initialize)
        .await
        .unwrap();
    assert_eq!(
        legacy.peer_info().unwrap().protocol_version,
        ProtocolVersion::V_2025_11_25
    );
    assert_aggregated(&legacy, &mut legacy_progress, "legacy").await;
    let ask_err = rpc_error(
        legacy
            .call_tool_once(CallToolRequestParams::new("stdio__ask"))
            .await,
    );
    assert_eq!(ask_err.data.unwrap()["relay"], "unsupported");
    legacy.cancel().await.unwrap();
}

#[tokio::test]
async fn scoped_stdio_bridge_strips_wrappers_blocks_cross_server_and_works_in_progressive_mode() {
    let upstream = HttpUpstream::start(|| Ok(Fixture)).await;
    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("http", upstream.endpoint());
    relay.success(&["config", "set", "disclosure", "progressive"]);
    relay.success(&["config", "set", "progressive.allow_direct_calls", "false"]);
    relay.start().await;

    let (handler, mut progress) = downstream(ClientCapabilities::default());
    let client = connect_modern(spawn_bridge(&relay, &["--server", "stdio"]), handler).await;
    assert!(client.peer_info().unwrap().instructions.is_none());

    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 8);
    assert!(tools.iter().any(|t| t.name == "echo") && tools.iter().any(|t| t.name == "link"));
    assert!(!tools.iter().any(|t| {
        t.name.contains("__") || t.name == "search_tools" || t.name == "execute_tool"
    }));

    let prompts = client.list_all_prompts().await.unwrap();
    assert_eq!((prompts.len(), prompts[0].name.as_str()), (1, "greet"));
    let resources = client.list_all_resources().await.unwrap();
    assert_eq!((resources.len(), resources[0].uri.as_str()), (1, DOCUMENT));
    let templates = client.list_all_resource_templates().await.unwrap();
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].uri_template, "fixture://items/{id}");

    assert_eq!(echo(&client, "echo", "scoped").await, "scoped");
    let linked = client
        .call_tool(CallToolRequestParams::new("link"))
        .await
        .unwrap();
    assert_eq!(link_uri(&linked.content[0]), DOCUMENT);
    assert_eq!(embedded_uri(&linked.content[1]), DOCUMENT);
    let prompt = client.get_prompt(greet_req("greet")).await.unwrap();
    assert_eq!(link_uri(&prompt.messages[1].content), DOCUMENT);

    let read = client.read_resource(read_req(DOCUMENT)).await.unwrap();
    let (uri, text) = text_contents(&read.contents[0]);
    assert_eq!(uri, DOCUMENT);
    assert!(text.contains(DOCUMENT));

    let expanded_uri = "fixture://items/a%2Fb";
    let expanded = client.read_resource(read_req(expanded_uri)).await.unwrap();
    assert_eq!(text_contents(&expanded.contents[0]).0, expanded_uri);

    let missing = rpc_error(client.read_resource(read_req("fixture://missing")).await);
    assert_eq!(missing.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(missing.data.unwrap(), json!({"uri": "fixture://missing"}));

    let cross_uri = "mcp-relay://http/?uri=fixture%3A%2F%2Fdocument%3Fx%3D1";
    let cross_err = rpc_error(client.read_resource(read_req(cross_uri)).await);
    assert_eq!(cross_err.code, ErrorCode::INVALID_PARAMS);
    let cross_tmpl = "mcp-relay://http/raw/fixture://items/{id}";
    let cross_comp = comp_req(Reference::for_resource(cross_tmpl), "id", "");
    let cross_cerr = rpc_error(client.complete(cross_comp).await);
    assert_eq!(cross_cerr.code, ErrorCode::INVALID_PARAMS);

    let p_ref = Reference::for_prompt("greet");
    assert_eq!(
        complete_values(&client, p_ref, "name", "a").await,
        ["alice"]
    );
    let r_ref = Reference::for_resource("fixture://items/{id}");
    assert_eq!(complete_values(&client, r_ref, "id", "").await, ["1", "2"]);

    assert_progress(&client, &mut progress, "progress").await;
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn plaintext_file_mode_error_paths_and_claude_desktop_snippet_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let run_cli = |args: &[&str]| file_cli(home, args).output().unwrap();

    let fixture = Relay::fixture_path();
    for args in [
        &["init"][..],
        &["add", "stdio", "--command", fixture.to_str().unwrap()],
        &["add", "paused", "--url", "https://example.com/mcp"],
        &["config", "set", "upstreams.paused.enabled", "false"],
    ] {
        assert!(run_cli(args).status.success(), "{args:?}");
    }

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg_path = home.join("config.toml");
    let cfg = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("7811", &port.to_string());
    std::fs::write(&cfg_path, cfg).unwrap();

    for (args, needle) in [
        (&["stdio"][..], "relay unavailable"),
        (
            &["stdio", "--server", "missing"][..],
            "unknown server missing",
        ),
        (&["stdio", "--server", "paused"][..], "disabled"),
    ] {
        let out = run_cli(args);
        assert!(!out.status.success(), "{args:?} must fail");
        assert!(out.stdout.is_empty(), "{args:?} wrote to stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
    }

    let _daemon = ChildGuard(
        file_cli(home, &["serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while !run_cli(&["status"]).status.success() {
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let creds: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("credentials.json")).unwrap()).unwrap();
    let token = creds["relay-access"].as_str().unwrap();

    let cfg_out = run_cli(&["client-config", "--client", "claude-desktop"]);
    assert!(cfg_out.status.success());
    let stdout = String::from_utf8_lossy(&cfg_out.stdout);
    assert!(!stdout.contains(token) && !stdout.contains("--vault-key-file"));

    let snippet: serde_json::Value = serde_json::from_slice(&cfg_out.stdout).unwrap();
    let entry = &snippet["mcpServers"]["relay"];
    let command = entry["command"].as_str().unwrap();
    let args: Vec<&str> = entry["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(args, ["--home", home.to_str().unwrap(), "stdio"]);

    let mut process = tokio::process::Command::new(command);
    process
        .env_remove("MCP_RELAY_VAULT_KEY_FILE")
        .env_remove("MCP_RELAY_VAULT")
        .args(&args);
    let (transport, _) = TokioChildProcess::builder(process)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let client = connect_modern(transport, downstream(ClientCapabilities::default()).0).await;
    let tools = client.list_all_tools().await.unwrap();
    assert!(tools.iter().any(|t| t.name == "stdio__echo"));
    assert_eq!(
        echo(&client, "stdio__echo", "claude-desktop").await,
        "claude-desktop"
    );
    client.cancel().await.unwrap();
}
