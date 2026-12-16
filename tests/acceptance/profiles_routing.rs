use crate::support::Relay;

async fn relay_with_sre_profile() -> Relay {
    let mut relay = Relay::with_stdio_fixture().await;
    let path = relay.directory.path().join("config.toml");
    let mut text = std::fs::read_to_string(&path).expect("config.toml is readable");
    text.push_str("\n[profiles]\nsre = [\"stdio\"]\n");
    std::fs::write(path, text).expect("config.toml is writable");
    relay.start().await;
    relay
}

#[tokio::test]
async fn root_and_profile_paths_serve_mcp_clients() {
    let mut relay = relay_with_sre_profile().await;
    let root = relay.endpoint.clone();

    let client = relay.client().await;
    assert!(!client.list_all_tools().await.unwrap().is_empty());
    client.cancel().await.unwrap();

    relay.endpoint = format!("{root}/sre");
    let client = relay.client().await;
    assert!(client.peer_info().is_some());
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn unknown_profiles_list_configured_names_without_reflection() {
    let relay = relay_with_sre_profile().await;
    let http = reqwest::Client::new();

    for segment in ["unknown", "sre+unknown", "sre/extra", "%3Cprobe%3E"] {
        let res = http
            .post(format!("{}/{segment}", relay.endpoint))
            .bearer_auth(&relay.token)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404, "{segment}");
        let body: serde_json::Value = res.json().await.unwrap();
        assert_eq!(
            body,
            serde_json::json!({"error": "unknown profile", "profiles": ["sre"]}),
            "{segment}"
        );
    }
}

#[tokio::test]
async fn profile_paths_require_the_relay_token() {
    let relay = relay_with_sre_profile().await;
    let http = reqwest::Client::new();

    for path in ["/sre", "/unknown"] {
        let res = http
            .post(format!("{}{path}", relay.endpoint))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401, "{path}");
    }

    let health = relay.endpoint.replace("/mcp", "/health");
    let res = http
        .get(&health)
        .bearer_auth(&relay.token)
        .send()
        .await
        .unwrap();
    assert_eq!(res.text().await.unwrap(), "ok");
}
