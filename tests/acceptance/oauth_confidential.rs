use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::support::{ClientAuth, ConfidentialProvider, Relay, rpc_error, text_of, tool_call};

fn browser() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot is set"))
            .join("System32\\whoami.exe")
    } else {
        "/usr/bin/true".into()
    }
}

async fn run_login(relay: &Relay, name: &str, client_id: &str, secret: &str) {
    let mut child = tokio::process::Command::from(relay.command())
        .args([
            "auth",
            "login",
            name,
            "--client-id",
            client_id,
            "--client-secret-stdin",
        ])
        .env("BROWSER", browser())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn auth login");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin
        .write_all(format!("{secret}\n").as_bytes())
        .await
        .expect("write client secret");
    drop(stdin);

    let mut lines = tokio::io::BufReader::new(child.stdout.take().expect("stdout")).lines();
    let auth_url = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.expect("read stdout line") {
            assert!(!line.contains(secret), "client secret leaked to stdout");
            if line.starts_with("http://") {
                return Some(line);
            }
        }
        None
    })
    .await
    .expect("auth URL timeout")
    .expect("authorization URL printed");
    assert_eq!(
        reqwest::get(&auth_url)
            .await
            .expect("auth callback")
            .status(),
        200
    );
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("login exit timeout")
        .expect("login output");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
}

#[tokio::test]
async fn confidential_oauth_basic_login_refreshes_and_persists_secret_across_restart() {
    let secret = "super-confidential-secret";
    let provider = ConfidentialProvider::start("conf-client", secret, ClientAuth::Basic).await;
    let mut relay = Relay::new().await;
    let url = provider.endpoint();
    relay.success(&["add", "conf", "--url", &url, "--auth", "oauth"]);

    for bad in [
        &["auth", "login", "conf", "--client-secret-stdin"][..],
        &["auth", "login", "conf", "--client-secret-prompt"][..],
        &[
            "auth",
            "login",
            "conf",
            "--client-id",
            "conf-client",
            "--client-secret-stdin",
            "--client-secret-prompt",
        ][..],
        &[
            "auth",
            "login",
            "conf",
            "--client-id",
            "conf-client",
            "--client-secret",
            "plaintext",
        ][..],
    ] {
        assert!(!relay.command().args(bad).output().unwrap().status.success());
    }

    run_login(&relay, "conf", "conf-client", secret).await;
    for path in ["vault/conf.enc", "config.toml"] {
        let raw = std::fs::read(relay.directory.path().join(path)).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains(secret));
    }
    let status = String::from_utf8(relay.success(&["auth", "status"]).stdout).unwrap();
    assert!(!status.contains(secret));

    tokio::time::sleep(Duration::from_secs(2)).await;
    relay.start().await;
    let client = relay.client().await;
    let r1 = client
        .call_tool(tool_call("conf__echo", serde_json::json!({"text": "r1"})))
        .await
        .unwrap();
    assert_eq!(text_of(&r1), "r1");
    assert_eq!(provider.refreshes(), 1);
    client.cancel().await.unwrap();

    relay.stop();
    provider.reject_second_access();
    relay.start().await;
    let client = relay.client().await;
    let r2 = client
        .call_tool(tool_call("conf__echo", serde_json::json!({"text": "r2"})))
        .await
        .unwrap();
    assert_eq!(text_of(&r2), "r2");
    assert_eq!(provider.refreshes(), 2);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn confidential_oauth_post_file_mode_probes_headers_and_keeps_legacy_entries_working() {
    let secret = "post-confidential-secret";
    let header_secret = "oauth-tenant-secret-val";
    let provider = ConfidentialProvider::start("post-client", secret, ClientAuth::Post).await;
    let url = provider.endpoint();

    let mut relay = Relay::new_file().await;
    relay.success(&["add", "confpost", "--url", &url, "--auth", "oauth"]);
    relay.success(&["add", "legacy", "--url", &url, "--auth", "oauth"]);
    relay.set_secret(
        &[
            "auth",
            "set",
            "confpost",
            "--header",
            "X-Oauth-Tenant",
            "--stdin",
        ],
        header_secret,
    );
    run_login(&relay, "confpost", "post-client", secret).await;

    assert!(provider.probe_headers().iter().any(|v| v == header_secret));

    let creds_path = relay.directory.path().join("credentials.json");
    let mut creds: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    assert_eq!(creds["confpost"]["client_secret"], secret);
    assert_eq!(
        creds["confpost"]["token_endpoint"],
        format!("{}/token", provider.base())
    );
    assert_eq!(creds["confpost.headers"]["X-Oauth-Tenant"], header_secret);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    creds.insert(
        "legacy".into(),
        serde_json::json!({
            "client_id": "legacy-public-client",
            "token_response": {
                "access_token": "legacy-access",
                "token_type": "Bearer",
                "expires_in": 3600
            },
            "granted_scopes": ["read"],
            "token_received_at": now,
            "issuer": provider.base()
        }),
    );
    std::fs::write(&creds_path, serde_json::to_vec_pretty(&creds).unwrap()).unwrap();

    let status = String::from_utf8(relay.success(&["auth", "status"]).stdout).unwrap();
    assert!(
        status.contains("secret headers: X-Oauth-Tenant"),
        "{status}"
    );
    assert!(!status.contains(secret) && !status.contains(header_secret));

    tokio::time::sleep(Duration::from_secs(2)).await;
    relay.start().await;
    let client = relay.client().await;
    let post = client
        .call_tool(tool_call(
            "confpost__echo",
            serde_json::json!({"text": "post-ok"}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&post), "post-ok");
    assert!(provider.refreshes() >= 1);

    let legacy = client
        .call_tool(tool_call(
            "legacy__echo",
            serde_json::json!({"text": "legacy-ok"}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&legacy), "legacy-ok");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn confidential_oauth_rejects_plaintext_token_endpoint_on_login_and_reconnect() {
    let secret = "plaintext-guard-secret";
    let provider = ConfidentialProvider::start("conf-client", secret, ClientAuth::Basic).await;
    let url = provider.endpoint();

    let mut relay = Relay::new().await;
    relay.success(&["add", "conf", "--url", &url, "--auth", "oauth"]);
    relay.success(&["add", "badlogin", "--url", &url, "--auth", "oauth"]);
    run_login(&relay, "conf", "conf-client", secret).await;
    let hits_after_login = provider.token_hits();

    provider.set_token_endpoint("http://attacker.example/token");

    let browser_log = relay.directory.path().join("browser.log");
    let mut child = tokio::process::Command::from(relay.command())
        .args([
            "auth",
            "login",
            "badlogin",
            "--client-id",
            "conf-client",
            "--client-secret-stdin",
        ])
        .env("BROWSER", Relay::fixture_path())
        .env("MCP_RELAY_TEST_LOG", &browser_log)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn auth login");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin
        .write_all(format!("{secret}\n").as_bytes())
        .await
        .expect("write client secret");
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("login exit timeout")
        .expect("login output");
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
    assert!(!browser_log.exists());

    relay.start().await;
    let client = relay.uncached_client().await;
    let err = rpc_error(
        client
            .call_tool(tool_call("conf__echo", serde_json::json!({"text": "no"})))
            .await,
    );
    assert_eq!(err.data.unwrap()["relay"], "unavailable");
    assert_eq!(provider.token_hits(), hits_after_login);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn confidential_oauth_rejects_and_clears_on_legacy_fallback_issuer_downgrade() {
    let secret = "downgrade-guard-secret";
    let provider = ConfidentialProvider::start("conf-client", secret, ClientAuth::Basic).await;
    let url = provider.endpoint();

    let mut relay = Relay::new().await;
    relay.success(&["add", "conf", "--url", &url, "--auth", "oauth"]);
    relay.set_secret(
        &[
            "auth",
            "set",
            "conf",
            "--header",
            "X-Oauth-Tenant",
            "--stdin",
        ],
        "tenant-keep",
    );
    run_login(&relay, "conf", "conf-client", secret).await;
    let hits_after_login = provider.token_hits();

    provider.downgrade_to_legacy_fallback();

    relay.start().await;
    let client = relay.uncached_client().await;
    let err = rpc_error(
        client
            .call_tool(tool_call("conf__echo", serde_json::json!({"text": "no"})))
            .await,
    );
    assert_eq!(err.data.unwrap()["relay"], "unavailable");
    assert_eq!(provider.token_hits(), hits_after_login);
    assert!(!relay.directory.path().join("vault/conf.enc").exists());

    let status = String::from_utf8(relay.success(&["auth", "status"]).stdout).unwrap();
    assert!(
        status.contains("secret headers: X-Oauth-Tenant"),
        "{status}"
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn confidential_oauth_clears_on_token_endpoint_redirect_and_keeps_headers() {
    let secret = "pin-guard-secret";
    let provider = ConfidentialProvider::start("conf-client", secret, ClientAuth::Basic).await;
    let url = provider.endpoint();

    let mut relay = Relay::new().await;
    relay.success(&["add", "conf", "--url", &url, "--auth", "oauth"]);
    relay.set_secret(
        &[
            "auth",
            "set",
            "conf",
            "--header",
            "X-Oauth-Tenant",
            "--stdin",
        ],
        "tenant-keep",
    );
    run_login(&relay, "conf", "conf-client", secret).await;
    let hits_after_login = provider.token_hits();

    provider.set_token_endpoint(&format!("{}/steal", provider.base()));

    relay.start().await;
    let client = relay.uncached_client().await;
    let err = rpc_error(
        client
            .call_tool(tool_call("conf__echo", serde_json::json!({"text": "no"})))
            .await,
    );
    assert_eq!(err.data.unwrap()["relay"], "unavailable");
    assert_eq!(provider.token_hits(), hits_after_login);
    assert_eq!(provider.steal_hits(), 0);
    assert!(!relay.directory.path().join("vault/conf.enc").exists());

    let status = String::from_utf8(relay.success(&["auth", "status"]).stdout).unwrap();
    assert!(
        status.contains("secret headers: X-Oauth-Tenant"),
        "{status}"
    );
    client.cancel().await.unwrap();
}
