use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use crate::support::{InspectingUpstream, Relay, text_of, tool_call};

fn append_config_headers(relay: &Relay, name: &str, headers: &[(&str, &str)]) {
    let path = relay.directory.path().join("config.toml");
    let mut text = std::fs::read_to_string(&path).expect("config.toml is readable");
    text.push_str(&format!("\n[upstreams.{name}.headers]\n"));
    for (key, value) in headers {
        text.push_str(&format!("{key:?} = {value:?}\n"));
    }
    std::fs::write(path, text).expect("config.toml is writable");
}

#[tokio::test]
async fn http_config_and_secret_headers_inject_override_mask_reload_and_clean_up() {
    let plain_upstream = InspectingUpstream::start().await;
    let bearer_upstream = InspectingUpstream::start().await;

    let mut relay = Relay::new().await;
    relay.add_http("plain", plain_upstream.endpoint());
    relay.success(&[
        "add",
        "bearer",
        "--url",
        bearer_upstream.endpoint(),
        "--auth",
        "bearer",
    ]);

    append_config_headers(
        &relay,
        "plain",
        &[("X-Tenant", "acme"), ("X-Shared", "from-config")],
    );
    append_config_headers(&relay, "bearer", &[("X-Client", "relay-test")]);

    let bearer_token = "bearer-secret-token-1";
    let api_key_v1 = "secret-api-key-v1";
    let api_key_v2 = "secret-api-key-v2";
    let shared_override = "secret-shared-override";
    let bearer_extra = "secret-bearer-extra";

    relay.set_secret(&["auth", "set", "bearer", "--stdin"], bearer_token);
    relay.set_secret(
        &["auth", "set", "plain", "--header", "x-api-key", "--stdin"],
        "stale-key-value",
    );
    relay.set_secret(
        &["auth", "set", "plain", "--header", "X-API-Key", "--stdin"],
        api_key_v1,
    );
    relay.set_secret(
        &["auth", "set", "plain", "--header", "x-shared", "--stdin"],
        shared_override,
    );
    relay.set_secret(
        &[
            "auth",
            "set",
            "bearer",
            "--header",
            "X-Extra-Secret",
            "--stdin",
        ],
        bearer_extra,
    );

    let status = String::from_utf8(relay.success(&["auth", "status"]).stdout).unwrap();
    assert!(status.contains("X-API-Key"), "{status}");
    assert!(status.contains("x-shared"), "{status}");
    assert!(status.contains("X-Extra-Secret"), "{status}");
    assert!(!status.contains("x-api-key"), "{status}");

    let config_raw = std::fs::read_to_string(relay.directory.path().join("config.toml")).unwrap();
    for secret in [
        bearer_token,
        api_key_v1,
        shared_override,
        bearer_extra,
        "stale-key-value",
    ] {
        assert!(!status.contains(secret));
        assert!(!config_raw.contains(secret));
    }
    let enc_headers =
        std::fs::read(relay.directory.path().join("vault/plain.headers.enc")).unwrap();
    assert!(!String::from_utf8_lossy(&enc_headers).contains(api_key_v1));

    relay.start().await;
    let client = relay.uncached_client().await;
    let plain_res = client
        .call_tool(tool_call("plain__echo", serde_json::json!({"text": "hi"})))
        .await
        .unwrap();
    assert_eq!(text_of(&plain_res), "hi");
    let bearer_res = client
        .call_tool(tool_call("bearer__echo", serde_json::json!({"text": "yo"})))
        .await
        .unwrap();
    assert_eq!(text_of(&bearer_res), "yo");

    assert!(plain_upstream.snapshot().iter().any(|req| {
        req.headers.get("x-tenant").map(String::as_str) == Some("acme")
            && req.headers.get("x-api-key").map(String::as_str) == Some(api_key_v1)
            && req.headers.get("x-shared").map(String::as_str) == Some(shared_override)
    }));
    assert!(bearer_upstream.snapshot().iter().any(|req| {
        req.headers.get("authorization").map(String::as_str)
            == Some(&format!("Bearer {bearer_token}"))
            && req.headers.get("x-client").map(String::as_str) == Some("relay-test")
            && req.headers.get("x-extra-secret").map(String::as_str) == Some(bearer_extra)
    }));

    plain_upstream.clear();
    relay.set_secret(
        &["auth", "set", "plain", "--header", "X-API-Key", "--stdin"],
        api_key_v2,
    );
    let mut rotated = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = client
            .call_tool(tool_call("plain__echo", serde_json::json!({"text": "rot"})))
            .await
            .unwrap();
        if plain_upstream
            .snapshot()
            .iter()
            .any(|req| req.headers.get("x-api-key").map(String::as_str) == Some(api_key_v2))
        {
            rotated = true;
            break;
        }
    }
    assert!(
        rotated,
        "secret header rotation must hot-reload without restart"
    );
    client.cancel().await.unwrap();
    relay.stop();

    let daemon_log = std::fs::read_to_string(relay.directory.path().join("daemon.log")).unwrap();
    for secret in [
        bearer_token,
        api_key_v1,
        api_key_v2,
        shared_override,
        bearer_extra,
    ] {
        assert!(!daemon_log.contains(secret));
    }

    relay.success(&["auth", "logout", "plain"]);
    assert!(
        !relay
            .directory
            .path()
            .join("vault/plain.headers.enc")
            .exists()
    );
    let after_logout = String::from_utf8(relay.success(&["auth", "status"]).stdout).unwrap();
    assert!(!after_logout.contains("X-API-Key"));

    relay.success(&["remove", "bearer"]);
    assert!(!relay.directory.path().join("vault/bearer.enc").exists());
    assert!(
        !relay
            .directory
            .path()
            .join("vault/bearer.headers.enc")
            .exists()
    );
}

#[tokio::test]
async fn http_headers_reject_forbidden_crlf_duplicates_and_wrong_targets() {
    let relay = Relay::with_stdio_fixture().await;
    relay.add_http("api", "https://example.com/mcp");

    let conflict = relay
        .command()
        .args(["auth", "set", "api", "--header", "X-Key", "--env", "VAR"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());

    let wrong_target = relay
        .command()
        .args(["auth", "set", "stdio", "--header", "X-Key", "--stdin"])
        .stdin(Stdio::piped())
        .output()
        .unwrap();
    assert!(!wrong_target.status.success());

    for forbidden in [
        "Authorization",
        "Proxy-Authorization",
        "Host",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "Accept",
        "Content-Type",
        "Mcp-Session-Id",
        "MCP-Protocol-Version",
        "Last-Event-Id",
    ] {
        let output = relay
            .command()
            .args(["auth", "set", "api", "--header", forbidden, "--stdin"])
            .stdin(Stdio::piped())
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "accepted forbidden header {forbidden}"
        );
    }

    let mut child = relay
        .command()
        .args(["auth", "set", "api", "--header", "X-Api-Key", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"good\r\nX-Injected: bad")
        .unwrap();
    let crlf_out = child.wait_with_output().unwrap();
    assert!(!crlf_out.status.success());
    assert!(!String::from_utf8_lossy(&crlf_out.stderr).contains("X-Injected"));

    let config_path = relay.directory.path().join("config.toml");
    let baseline = std::fs::read_to_string(&config_path).unwrap();
    for bad_snippet in [
        "\n[upstreams.api.headers]\nAuthorization = \"Bearer nope\"\n",
        "\n[upstreams.api.headers]\nHost = \"evil.example\"\n",
        "\n[upstreams.api.headers]\nX-Tenant = \"a\\r\\nb\"\n",
        "\n[upstreams.api.headers]\nX-Tenant = \"one\"\nx-tenant = \"two\"\n",
    ] {
        std::fs::write(&config_path, format!("{baseline}{bad_snippet}")).unwrap();
        let output = relay.command().arg("list").output().unwrap();
        assert!(
            !output.status.success(),
            "accepted invalid config headers: {bad_snippet:?}"
        );
    }
    std::fs::write(&config_path, baseline).unwrap();
}

#[tokio::test]
async fn http_secret_headers_coexist_with_bearer_in_file_storage_mode() {
    let upstream = InspectingUpstream::start().await;
    let mut relay = Relay::new_file().await;
    relay.success(&[
        "add",
        "api",
        "--url",
        upstream.endpoint(),
        "--auth",
        "bearer",
    ]);

    relay.set_secret(&["auth", "set", "api", "--stdin"], "file-bearer-token");
    relay.set_secret(
        &["auth", "set", "api", "--header", "X-Api-Key", "--stdin"],
        "file-header-secret",
    );

    let creds_path = relay.directory.path().join("credentials.json");
    let creds: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    assert_eq!(creds["api"], "file-bearer-token");
    assert_eq!(creds["api.headers"]["X-Api-Key"], "file-header-secret");

    relay.start().await;
    let client = relay.client().await;
    let reply = client
        .call_tool(tool_call("api__echo", serde_json::json!({"text": "ok"})))
        .await
        .unwrap();
    assert_eq!(text_of(&reply), "ok");
    client.cancel().await.unwrap();
    relay.stop();

    assert!(upstream.snapshot().iter().any(|req| {
        req.headers.get("authorization").map(String::as_str) == Some("Bearer file-bearer-token")
            && req.headers.get("x-api-key").map(String::as_str) == Some("file-header-secret")
    }));

    relay.success(&["auth", "logout", "api"]);
    let after: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&creds_path).unwrap()).unwrap();
    assert!(after.get("api").is_none());
    assert!(after.get("api.headers").is_none());
}

#[tokio::test]
async fn http_urls_forward_non_secret_query_params_and_reject_unsafe_urls() {
    let upstream = InspectingUpstream::start().await;
    let mut relay = Relay::new().await;
    let queried_url = format!("{}?toolsets=issues&readonly=true", upstream.endpoint());
    relay.add_http("queried", &queried_url);

    for bad_url in [
        "http://example.com/mcp",
        "https://user:pass@example.com/mcp",
        "https://example.com/mcp#frag",
        "https://example.com/mcp?token=abc",
        "https://example.com/mcp?key=abc",
        "https://example.com/mcp?api_key=abc",
        "https://example.com/mcp?apikey=abc",
        "https://example.com/mcp?secret=abc",
        "https://example.com/mcp?password=abc",
        "https://example.com/mcp?auth=abc",
        "https://example.com/mcp?access_token=abc",
        "https://example.com/mcp?API-KEY=abc",
        "https://example.com/mcp?Access-Token=abc",
        "https://example.com/mcp?api%5Fkey=abc",
        "https://example.com/mcp?%74%6f%6b%65%6e=abc",
    ] {
        let output = relay
            .command()
            .args(["add", "bad", "--url", bad_url])
            .output()
            .unwrap();
        assert!(!output.status.success(), "accepted unsafe URL {bad_url}");
    }

    relay.start().await;
    let client = relay.client().await;
    let reply = client
        .call_tool(tool_call(
            "queried__echo",
            serde_json::json!({"text": "query-ok"}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&reply), "query-ok");
    client.cancel().await.unwrap();

    assert!(
        upstream
            .snapshot()
            .iter()
            .any(|req| { req.query.as_deref() == Some("toolsets=issues&readonly=true") })
    );
}
