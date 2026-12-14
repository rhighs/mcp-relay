use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rmcp::model::CallToolRequestParams;

use crate::support::Relay;

#[tokio::test]
async fn explicit_configuration_works_without_home_and_init_is_idempotent() {
    let relay = Relay::new().await;
    let before = std::fs::read(relay.directory.path().join("vault/relay-access.enc")).unwrap();
    let output = relay
        .command()
        .arg("init")
        .env_remove("HOME")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "explicit --home must work in containers without HOME"
    );
    assert_eq!(
        before,
        std::fs::read(relay.directory.path().join("vault/relay-access.enc")).unwrap(),
        "init must preserve the existing vault token"
    );
    let output = relay
        .command()
        .args(["add", "relay-access", "--url", "https://example.com/mcp"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "the local credential namespace is reserved"
    );
    relay.success(&["add", "one", "--url", "https://example.com/mcp"]);
    let output = relay
        .command()
        .args(["add", "one", "--url", "https://other.example/mcp"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "upstream identity changes require explicit removal"
    );
    relay.success(&["remove", "one"]);
    assert!(relay.success(&["list"]).stdout.is_empty());
}

#[tokio::test]
async fn cancelled_clients_release_capacity_before_the_request_timeout() {
    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "stdio",
        "--command",
        Relay::fixture_path().to_str().unwrap(),
    ]);
    relay.start().await;
    let client = relay.client().await;
    client.list_all_tools().await.unwrap();
    let mut pending = Vec::new();
    for _ in 0..2 {
        let peer = client.peer().clone();
        pending.push(tokio::spawn(async move {
            peer.call_tool(CallToolRequestParams::new("stdio__slow"))
                .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    for task in pending {
        task.abort();
        let _ = task.await;
    }
    let started = Instant::now();
    loop {
        if client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await
            .is_ok()
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellation must not wait for the two-second deadline"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn unavailable_upstreams_do_not_hide_healthy_catalogues() {
    let mut relay = Relay::new().await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    relay.add_http("dead", &format!("http://{address}/mcp"));
    relay.success(&[
        "add",
        "stdio",
        "--command",
        Relay::fixture_path().to_str().unwrap(),
    ]);
    relay.start().await;
    let client = relay.client().await;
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
async fn secret_input_is_encrypted_and_never_echoed_or_written_to_configuration() {
    let relay = Relay::new().await;
    relay.success(&[
        "add",
        "bearer",
        "--url",
        "https://example.com/mcp",
        "--auth",
        "bearer",
    ]);
    let mut child = relay
        .command()
        .args(["auth", "set", "bearer", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"acceptance-secret-credential\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "credential storage failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for bytes in [
        output.stdout,
        output.stderr,
        std::fs::read(relay.directory.path().join("config.toml")).unwrap(),
        std::fs::read(relay.directory.path().join("vault/bearer.enc")).unwrap(),
    ] {
        assert!(
            !String::from_utf8_lossy(&bytes).contains("acceptance-secret-credential"),
            "credential leaked outside the encrypted boundary"
        );
    }
    relay.success(&["auth", "logout", "bearer"]);
    assert!(!relay.directory.path().join("vault/bearer.enc").exists());
}

#[tokio::test]
async fn stdio_secrets_are_injected_from_the_vault_without_ambient_credentials() {
    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "stdio",
        "--command",
        Relay::fixture_path().to_str().unwrap(),
    ]);
    let mut child = relay
        .command()
        .args([
            "auth",
            "set",
            "stdio",
            "--env",
            "TEST_PROVIDER_TOKEN",
            "--stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"encrypted-stdio-secret")
        .unwrap();
    assert!(child.wait().unwrap().success());
    relay.start().await;
    let client = relay.client().await;
    for (key, expected) in [
        ("TEST_PROVIDER_TOKEN", "encrypted-stdio-secret"),
        ("AMBIENT_SHOULD_NOT_REACH_UPSTREAM", ""),
    ] {
        let mut request = CallToolRequestParams::new("stdio__echo");
        request.arguments = Some(serde_json::from_value(serde_json::json!({"env":key})).unwrap());
        let response = client.call_tool(request).await.unwrap();
        assert_eq!(response.content[0].as_text().unwrap().text, expected);
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn negotiates_legacy_clients_and_rejects_oversize_requests() {
    let mut relay = Relay::new().await;
    relay.start().await;
    let http = reqwest::Client::new();
    let response = http.post(&relay.endpoint).bearer_auth(&relay.token)
        .header("accept", "application/json, text/event-stream")
        .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"legacy-acceptance","version":"1"}}}))
        .send().await.unwrap();
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["result"]["protocolVersion"], "2025-11-25");
    let response = http
        .post(&relay.endpoint)
        .bearer_auth(&relay.token)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body("x".repeat(1024 * 1024 + 1))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        413,
        "SDK transport must enforce the body-size limit"
    );
    let client = relay.client().await;
    assert_eq!(
        client.peer_info().unwrap().protocol_version.as_str(),
        "2026-07-28"
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn provider_error_text_reaches_the_client_but_never_the_daemon_log() {
    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "stdio",
        "--command",
        Relay::fixture_path().to_str().unwrap(),
    ]);
    relay.start().await;
    let client = relay.client().await;
    let mut request = CallToolRequestParams::new("stdio__echo");
    request.arguments =
        Some(serde_json::from_value(serde_json::json!({"protocol_error":true})).unwrap());
    let Err(rmcp::ServiceError::McpError(error)) = client.call_tool(request).await else {
        panic!("upstream errors must reach the client as JSON-RPC errors");
    };
    assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    assert_eq!(error.message, "provider-echo-secret-must-not-be-logged");
    let log = std::fs::read_to_string(relay.directory.path().join("daemon.log")).unwrap();
    assert!(
        !log.contains("provider-echo-secret"),
        "untrusted provider error text must not be recorded in the daemon log"
    );
    client.cancel().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_drains_in_flight_requests_before_exiting() {
    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "stdio",
        "--command",
        Relay::fixture_path().to_str().unwrap(),
    ]);
    relay.start().await;
    let client = relay.client().await;
    client.list_all_tools().await.unwrap();
    let peer = client.peer().clone();
    let pending = tokio::spawn(async move {
        let mut request = CallToolRequestParams::new("stdio__echo");
        request.arguments =
            Some(serde_json::from_value(serde_json::json!({"delay_ms":700})).unwrap());
        peer.call_tool(request).await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    let mut child = relay.terminate();
    let response = pending
        .await
        .unwrap()
        .expect("in-flight call must complete");
    assert!(
        serde_json::to_string(&response)
            .unwrap()
            .contains("delay_ms")
    );
    let status = tokio::task::spawn_blocking(move || child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success(), "graceful shutdown must exit cleanly");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "drain must not wait for the forced shutdown deadline"
    );
}

#[tokio::test]
async fn relative_vault_key_file_is_resolved_before_it_is_written() {
    let relay = Relay::new().await;
    let output = Command::new(env!("CARGO_BIN_EXE_mcp-relay"))
        .current_dir(relay.directory.path())
        .arg("--home")
        .arg(relay.directory.path())
        .args(["--vault-key-file", "key", "client-config"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (absolute, quote) = if cfg!(windows) {
        (relay.directory.path().join("key"), '"')
    } else {
        (
            relay.directory.path().canonicalize().unwrap().join("key"),
            '\'',
        )
    };
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(&format!(
            "--vault-key-file {quote}{}{quote}",
            absolute.display()
        )),
        "client-config must carry an absolute key path"
    );
}
