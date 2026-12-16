use rmcp::model::{
    ArgumentInfo, CallToolRequestParams, CompleteRequestParams, GetPromptRequestParams,
    ReadResourceRequestParams, Reference,
};

use crate::support::{Fixture, HttpUpstream, Relay, rpc_error, text_of, tool_call};

const SIGNOZ_TOOLS: [&str; 8] = [
    "signoz__ask",
    "signoz__echo",
    "signoz__failure",
    "signoz__legacy-ask",
    "signoz__link",
    "signoz__progress",
    "signoz__rich",
    "signoz__slow",
];

struct Setup {
    relay: Relay,
    root: String,
    _upstreams: [HttpUpstream; 2],
}

async fn setup(disclosure: &str) -> Setup {
    let signoz = HttpUpstream::start(|| Ok(Fixture)).await;
    let cloudflare = HttpUpstream::start(|| Ok(Fixture)).await;
    let mut relay = Relay::with_stdio_fixture().await;
    relay.add_http("signoz", signoz.endpoint());
    relay.add_http("cloudflare", cloudflare.endpoint());
    relay.success(&["config", "set", "disclosure", disclosure]);
    if disclosure == "progressive" {
        relay.success(&["config", "set", "progressive.expose_list_servers", "true"]);
        relay.success(&["config", "set", "progressive.expose_describe_tool", "true"]);
    }
    let path = relay.directory.path().join("config.toml");
    let mut text = std::fs::read_to_string(&path).expect("config.toml is readable");
    text.push_str(
        "\n[profiles]\nsre = [\"signoz\", \"cloudflare:ec*\"]\nanalytics = [\"stdio\"]\n",
    );
    std::fs::write(path, text).expect("config.toml is writable");
    relay.start().await;
    let root = relay.endpoint.clone();

    Setup {
        relay,
        root,
        _upstreams: [signoz, cloudflare],
    }
}

impl Setup {
    async fn client(
        &mut self,
        suffix: &str,
    ) -> rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig> {
        self.relay.endpoint = format!("{}{suffix}", self.root);
        self.relay.uncached_client().await
    }
}

fn sorted(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().collect();
    names.sort();
    names
}

fn json_body(response: &rmcp::model::CallToolResult) -> serde_json::Value {
    serde_json::from_str(text_of(response)).expect("meta-tool returns JSON text")
}

fn prompt(name: &str) -> GetPromptRequestParams {
    serde_json::from_value(serde_json::json!({"name": name})).expect("prompt request is valid")
}

#[tokio::test]
async fn flat_profile_narrows_tools_and_rejects_out_of_profile_calls() {
    let mut setup = setup("flat").await;

    let client = setup.client("/sre").await;
    let tools = client.list_all_tools().await.unwrap();
    let mut expected: Vec<String> = SIGNOZ_TOOLS.iter().map(|name| (*name).into()).collect();
    expected.insert(0, "cloudflare__echo".into());
    assert_eq!(
        sorted(tools.into_iter().map(|tool| tool.name.into())),
        expected
    );

    let echoed = client
        .call_tool(tool_call(
            "cloudflare__echo",
            serde_json::json!({"text": "in-profile"}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&echoed), "in-profile");
    for name in ["cloudflare__link", "stdio__echo"] {
        let error = rpc_error(client.call_tool(CallToolRequestParams::new(name)).await);
        assert_eq!(error.message, format!("tool not in profile {name}"));
    }
    client.cancel().await.unwrap();

    let client = setup.client("/sre+analytics").await;
    let names = sorted(
        client
            .list_all_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|tool| tool.name.into()),
    );
    assert!(names.contains(&"stdio__link".to_owned()));
    assert!(names.contains(&"signoz__link".to_owned()));
    assert!(names.contains(&"cloudflare__echo".to_owned()));
    assert!(!names.contains(&"cloudflare__link".to_owned()));
    client.cancel().await.unwrap();

    let client = setup.client("").await;
    let names = sorted(
        client
            .list_all_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|tool| tool.name.into()),
    );
    assert_eq!(names.len(), 24);
    assert!(names.contains(&"cloudflare__link".to_owned()));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn profile_filters_prompts_resources_and_completions_by_server_only() {
    let mut setup = setup("flat").await;
    let client = setup.client("/sre").await;

    let prompts = client.list_all_prompts().await.unwrap();
    assert_eq!(
        sorted(prompts.into_iter().map(|prompt| prompt.name)),
        ["cloudflare__greet", "signoz__greet"]
    );
    let resources = client.list_all_resources().await.unwrap();
    let uris = sorted(resources.into_iter().map(|resource| resource.uri));
    assert_eq!(uris.len(), 2);
    assert!(uris[0].starts_with("mcp-relay://cloudflare/"));
    assert!(uris[1].starts_with("mcp-relay://signoz/"));
    let templates = client.list_all_resource_templates().await.unwrap();
    let templates = sorted(templates.into_iter().map(|template| template.uri_template));
    assert_eq!(templates.len(), 2);
    assert!(templates[0].starts_with("mcp-relay://cloudflare/"));
    assert!(templates[1].starts_with("mcp-relay://signoz/"));

    assert!(
        !client
            .get_prompt(prompt("cloudflare__greet"))
            .await
            .unwrap()
            .messages
            .is_empty()
    );
    let error = rpc_error(client.get_prompt(prompt("stdio__greet")).await);
    assert_eq!(error.message, "server not in profile stdio");

    let stdio_document = uris[0].replace("cloudflare", "stdio");
    let error = rpc_error(
        client
            .read_resource(ReadResourceRequestParams::new(&stdio_document))
            .await,
    );
    assert_eq!(error.message, "server not in profile stdio");
    assert!(
        client
            .read_resource(ReadResourceRequestParams::new(&uris[0]))
            .await
            .is_ok()
    );

    let error = rpc_error(
        client
            .complete(CompleteRequestParams::new(
                Reference::for_prompt("stdio__greet"),
                ArgumentInfo::new("name", "a"),
            ))
            .await,
    );
    assert_eq!(error.message, "server not in profile stdio");
    assert!(
        client
            .complete(CompleteRequestParams::new(
                Reference::for_prompt("signoz__greet"),
                ArgumentInfo::new("name", "a"),
            ))
            .await
            .is_ok()
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn progressive_profile_narrows_discovery_and_execute() {
    let mut setup = setup("progressive").await;
    let client = setup.client("/sre").await;

    let servers = json_body(
        &client
            .call_tool(CallToolRequestParams::new("list_servers"))
            .await
            .unwrap(),
    );
    let names: Vec<&str> = servers["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|server| server["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["cloudflare", "signoz"]);

    let searched = json_body(
        &client
            .call_tool(tool_call("search_tools", serde_json::json!({"limit": 100})))
            .await
            .unwrap(),
    );
    let mut found: Vec<String> = searched["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            format!(
                "{}__{}",
                tool["server"].as_str().unwrap(),
                tool["name"].as_str().unwrap()
            )
        })
        .collect();
    found.retain(|name| !name.starts_with("signoz__long-"));
    found.sort();
    let mut expected: Vec<String> = SIGNOZ_TOOLS.iter().map(|name| (*name).into()).collect();
    expected.insert(0, "cloudflare__echo".into());
    assert_eq!(found, expected);

    let lookup = rpc_error(
        client
            .call_tool(tool_call(
                "search_tools",
                serde_json::json!({"tool": "cloudflare__link"}),
            ))
            .await,
    );
    assert!(
        lookup.message.contains("unknown tool(s)"),
        "{}",
        lookup.message
    );
    let described = rpc_error(
        client
            .call_tool(tool_call(
                "describe_tool",
                serde_json::json!({"server": "cloudflare", "tool": "link"}),
            ))
            .await,
    );
    assert!(described.message.contains("unknown tool(s) on cloudflare"));
    assert!(
        rpc_error(
            client
                .call_tool(tool_call(
                    "search_tools",
                    serde_json::json!({"server": "stdio"}),
                ))
                .await,
        )
        .message
        .contains("unknown upstream")
    );

    let error = rpc_error(
        client
            .call_tool(tool_call(
                "execute_tool",
                serde_json::json!({"tool": "cloudflare__link"}),
            ))
            .await,
    );
    assert_eq!(error.message, "tool not in profile cloudflare__link");
    let error = rpc_error(
        client
            .call_tool(CallToolRequestParams::new("stdio__echo"))
            .await,
    );
    assert_eq!(error.message, "tool not in profile stdio__echo");
    let echoed = client
        .call_tool(tool_call(
            "execute_tool",
            serde_json::json!({"tool": "cloudflare__echo", "arguments": {"text": "ok"}}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&echoed), "ok");
    client.cancel().await.unwrap();

    let client = setup.client("").await;
    let servers = json_body(
        &client
            .call_tool(CallToolRequestParams::new("list_servers"))
            .await
            .unwrap(),
    );
    assert_eq!(servers["servers"].as_array().unwrap().len(), 3);
    client.cancel().await.unwrap();
}
