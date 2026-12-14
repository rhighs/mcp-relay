use std::io::Write;
use std::process::{Command, Stdio};

use crate::support::{Relay, text_of, tool_call};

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
    let mut relay = Relay::with_stdio_fixture().await;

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
        let response = client
            .call_tool(tool_call("stdio__echo", serde_json::json!({"env": key})))
            .await
            .unwrap();
        assert_eq!(text_of(&response), expected);
    }

    client.cancel().await.unwrap();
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

#[tokio::test]
async fn rejects_unauthorized_browser_and_rebinding_requests() {
    let mut relay = Relay::new().await;
    relay.start().await;

    let http = reqwest::Client::new();
    let url = relay.endpoint.replace("/mcp", "/health");

    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    assert_eq!(
        http.get(&url)
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.get(&url)
            .bearer_auth(&relay.token)
            .header("Origin", "https://attacker.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        http.get(&url)
            .bearer_auth(&relay.token)
            .header("Host", "attacker.example")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        http.get(&url)
            .bearer_auth(&relay.token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    let output = relay
        .command()
        .args(["auth", "logout", "relay-access"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "logout must not delete the local gateway token"
    );

    relay.success(&["status"]);
}
