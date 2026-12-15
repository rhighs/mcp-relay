use std::io::Write;
use std::process::{Command, Stdio};

use crate::support::Relay;

#[tokio::test]
async fn default_init_stores_credentials_in_plaintext_json_and_serves_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let bin = env!("CARGO_BIN_EXE_mcp-relay");
    let run_cli = |args: &[&str]| {
        let mut command = Command::new(bin);
        command
            .env_remove("MCP_RELAY_VAULT_KEY_FILE")
            .env_remove("MCP_RELAY_VAULT")
            .arg("--home")
            .arg(home)
            .args(args);
        command.output().unwrap()
    };

    let init = run_cli(&["init"]);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(!home.join("vault").exists());
    assert!(
        std::fs::read_to_string(home.join("config.toml"))
            .unwrap()
            .contains("credentials = \"file\"")
    );

    let creds_path = home.join("credentials.json");
    let before: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    let relay_token = before["relay-access"].as_str().unwrap().to_owned();
    assert!(!relay_token.is_empty());

    let reinit = run_cli(&["init"]);
    assert!(
        reinit.status.success(),
        "{}",
        String::from_utf8_lossy(&reinit.stderr)
    );
    let after: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    assert_eq!(after["relay-access"].as_str().unwrap(), relay_token);

    let key_rejected = Command::new(bin)
        .env_remove("MCP_RELAY_VAULT")
        .arg("--home")
        .arg(home)
        .arg("--vault-key-file")
        .arg(home.join("key"))
        .arg("credential-header")
        .output()
        .unwrap();
    assert!(!key_rejected.status.success());

    let add_bearer = run_cli(&[
        "add",
        "bearer",
        "--url",
        "https://example.com/mcp",
        "--auth",
        "bearer",
    ]);
    assert!(add_bearer.status.success());

    let mut set_bearer = Command::new(bin)
        .env_remove("MCP_RELAY_VAULT_KEY_FILE")
        .env_remove("MCP_RELAY_VAULT")
        .arg("--home")
        .arg(home)
        .args(["auth", "set", "bearer", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    set_bearer
        .stdin
        .take()
        .unwrap()
        .write_all(b"plain-bearer-token\n")
        .unwrap();
    assert!(set_bearer.wait().unwrap().success());

    let fixture = Relay::fixture_path();
    let add_stdio = run_cli(&["add", "stdio", "--command", fixture.to_str().unwrap()]);
    assert!(add_stdio.status.success());

    let mut set_stdio = Command::new(bin)
        .env_remove("MCP_RELAY_VAULT_KEY_FILE")
        .env_remove("MCP_RELAY_VAULT")
        .arg("--home")
        .arg(home)
        .args([
            "auth",
            "set",
            "stdio",
            "--env",
            "TEST_PROVIDER_TOKEN",
            "--stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    set_stdio
        .stdin
        .take()
        .unwrap()
        .write_all(b"plain-stdio-secret")
        .unwrap();
    assert!(set_stdio.wait().unwrap().success());

    let creds: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    assert_eq!(creds["bearer"], "plain-bearer-token");
    assert_eq!(creds["stdio"]["TEST_PROVIDER_TOKEN"], "plain-stdio-secret");
    assert!(!home.join("vault").exists());

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg_path = home.join("config.toml");
    let cfg_text = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("7811", &port.to_string());
    std::fs::write(&cfg_path, cfg_text).unwrap();

    let mut server = Command::new(bin)
        .env_remove("MCP_RELAY_VAULT_KEY_FILE")
        .env_remove("MCP_RELAY_VAULT")
        .arg("--home")
        .arg(home)
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut ready = false;
    for _ in 0..100 {
        if run_cli(&["status"]).status.success() {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(ready, "file-mode relay did not become healthy");

    let header_out = run_cli(&["credential-header"]);
    assert!(header_out.status.success());
    let header_json: serde_json::Value = serde_json::from_slice(&header_out.stdout).unwrap();
    assert_eq!(
        header_json["Authorization"],
        format!("Bearer {relay_token}")
    );

    let client_cfg = run_cli(&["client-config"]);
    assert!(client_cfg.status.success());
    let client_cfg_text = String::from_utf8_lossy(&client_cfg.stdout);
    assert!(!client_cfg_text.contains("--vault-key-file"));

    let run_out = run_cli(&[
        "run",
        "stdio",
        "call",
        "echo",
        "{\"text\":\"probe\",\"env\":\"TEST_PROVIDER_TOKEN\"}",
    ]);
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run_out.stdout).contains("plain-stdio-secret"),
        "{}",
        String::from_utf8_lossy(&run_out.stdout)
    );

    let _ = server.kill();
    let _ = server.wait();

    assert!(run_cli(&["auth", "logout", "bearer"]).status.success());
    assert!(run_cli(&["remove", "stdio"]).status.success());
    let final_creds: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    assert!(final_creds.get("bearer").is_none());
    assert!(final_creds.get("stdio").is_none());
    assert_eq!(final_creds["relay-access"].as_str().unwrap(), relay_token);
}

#[tokio::test]
async fn init_vault_flag_switches_existing_file_config_to_encrypted_vault() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let key = home.join("key");
    let bin = env!("CARGO_BIN_EXE_mcp-relay");

    let init = Command::new(bin)
        .env_remove("MCP_RELAY_VAULT_KEY_FILE")
        .env_remove("MCP_RELAY_VAULT")
        .arg("--home")
        .arg(home)
        .arg("init")
        .output()
        .unwrap();
    assert!(init.status.success());

    let add = Command::new(bin)
        .arg("--home")
        .arg(home)
        .args(["add", "one", "--url", "https://example.com/mcp"])
        .output()
        .unwrap();
    assert!(add.status.success());

    let keygen = Command::new(bin)
        .args(["keygen", "--out"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(keygen.status.success());

    let switched = Command::new(bin)
        .arg("--home")
        .arg(home)
        .arg("--vault-key-file")
        .arg(&key)
        .args(["init", "--vault"])
        .output()
        .unwrap();
    assert!(
        switched.status.success(),
        "{}",
        String::from_utf8_lossy(&switched.stderr)
    );
    assert!(
        String::from_utf8_lossy(&switched.stdout)
            .contains("Existing plaintext credentials.json was left untouched")
    );
    assert!(
        std::fs::read_to_string(home.join("config.toml"))
            .unwrap()
            .contains("credentials = \"vault\"")
    );
    assert!(home.join("vault/relay-access.enc").is_file());
    assert!(home.join("credentials.json").is_file());

    let listed = Command::new(bin)
        .arg("--home")
        .arg(home)
        .arg("list")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&listed.stdout).contains("one"));
}

#[tokio::test]
async fn bearer_auth_refuses_stored_oauth_json_object_in_credentials_json() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let bin = env!("CARGO_BIN_EXE_mcp-relay");
    let run_cli = |args: &[&str]| {
        Command::new(bin)
            .env_remove("MCP_RELAY_VAULT_KEY_FILE")
            .env_remove("MCP_RELAY_VAULT")
            .arg("--home")
            .arg(home)
            .args(args)
            .output()
            .unwrap()
    };

    assert!(run_cli(&["init"]).status.success());
    assert!(
        run_cli(&[
            "add",
            "leaked",
            "--url",
            "https://example.com/mcp",
            "--auth",
            "bearer",
        ])
        .status
        .success()
    );

    let creds_path = home.join("credentials.json");
    let mut creds: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    creds["leaked"] = serde_json::json!({
        "client_id": "cid",
        "token_response": {"access_token": "tok", "refresh_token": "secret-refresh"}
    });
    std::fs::write(&creds_path, serde_json::to_vec_pretty(&creds).unwrap()).unwrap();

    let status = run_cli(&["auth", "status"]);
    assert!(status.status.success());
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(stdout.contains("invalid credential"), "{stdout}");
    assert!(!stdout.contains("secret-refresh"));
}
