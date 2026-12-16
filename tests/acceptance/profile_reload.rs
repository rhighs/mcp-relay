use crate::support::{Fixture, HttpUpstream, Relay};

async fn tool_names(relay: &Relay) -> Vec<String> {
    let client = relay.uncached_client().await;
    let mut names: Vec<String> = client
        .list_all_tools()
        .await
        .expect("profile tools list")
        .into_iter()
        .map(|tool| tool.name.into())
        .collect();
    client.cancel().await.expect("client closes");
    names.sort();
    names
}

#[tokio::test]
async fn profile_edit_changes_live_tool_list_without_restart() {
    let signoz = HttpUpstream::start(|| Ok(Fixture)).await;
    let cloudflare = HttpUpstream::start(|| Ok(Fixture)).await;
    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("signoz", signoz.endpoint());
    relay.add_http("cloudflare", cloudflare.endpoint());
    relay.success(&["profile", "add", "sre", "signoz"]);
    relay.start().await;
    relay.endpoint = format!("{}/sre", relay.endpoint);

    let before = tool_names(&relay).await;
    assert!(!before.is_empty());
    assert!(before.iter().all(|name| name.starts_with("signoz__")));

    relay.success(&["profile", "rm", "sre"]);
    relay.success(&["profile", "add", "sre", "cloudflare:ec*"]);

    assert_eq!(tool_names(&relay).await, ["cloudflare__echo"]);
}
