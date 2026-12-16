use std::process::{Output, Stdio};

use rmcp::ServiceExt;
use rmcp::transport::TokioChildProcess;

use crate::support::Relay;

fn fixture() -> String {
    Relay::fixture_path()
        .to_str()
        .expect("fixture path is UTF-8")
        .to_owned()
}

async fn relay_with_servers() -> Relay {
    let relay = Relay::with_stdio_fixture().await;
    let fixture = fixture();
    relay.success(&["add", "signoz", "--command", &fixture]);
    relay.success(&["add", "cloudflare", "--command", &fixture]);
    relay
}

fn failure(relay: &Relay, args: &[&str]) -> String {
    let output = relay.command().args(args).output().expect("command runs");
    assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn config_text(relay: &Relay) -> String {
    std::fs::read_to_string(relay.directory.path().join("config.toml")).expect("config readable")
}

#[tokio::test]
async fn profile_add_list_rm_and_server_removal_keep_config_consistent() {
    let relay = relay_with_servers().await;

    relay.success(&["profile", "add", "sre", "signoz", "cloudflare:dns_*"]);
    relay.success(&["profile", "add", "ops", "signoz:logs_*", "stdio"]);
    let text = config_text(&relay);
    assert!(text.contains("[profiles]"), "{text}");
    assert!(text.contains("\"cloudflare:dns_*\""), "{text}");

    let listed = stdout(&relay.success(&["profile", "list"]));
    assert!(listed.contains("sre"), "{listed}");
    assert!(listed.contains("signoz cloudflare:dns_*"), "{listed}");

    let cases: [(&[&str], &str); 4] = [
        (&["profile", "add", "web", "posthog"], "unknown server"),
        (&["profile", "add", "health", "signoz"], "reserved"),
        (&["profile", "add", "a+b", "signoz"], "'+'"),
        (&["profile", "add", "sre", "signoz"], "already exists"),
    ];
    for (args, expected) in cases {
        let err = failure(&relay, args);
        assert!(err.contains(expected), "{args:?}: {err}");
    }
    assert!(failure(&relay, &["profile", "rm", "web"]).contains("unknown profile"));
    assert!(!config_text(&relay).contains("posthog"));

    relay.success(&["remove", "signoz"]);
    let cfg: toml::Value = toml::from_str(&config_text(&relay)).expect("config parses");
    assert_eq!(
        cfg["profiles"]["sre"],
        toml::Value::Array(vec!["cloudflare:dns_*".into()])
    );
    assert_eq!(
        cfg["profiles"]["ops"],
        toml::Value::Array(vec!["stdio".into()])
    );

    relay.success(&["profile", "rm", "sre"]);
    let listed = stdout(&relay.success(&["profile", "list"]));
    assert!(!listed.contains("sre"), "{listed}");
    assert!(listed.contains("ops"), "{listed}");
}

#[tokio::test]
async fn client_config_prints_profile_urls_and_rejects_unknown_profiles() {
    let relay = relay_with_servers().await;
    relay.success(&["profile", "add", "sre", "signoz"]);
    relay.success(&["profile", "add", "analytics", "stdio"]);

    let plain = stdout(&relay.success(&["client-config"]));
    assert!(
        plain.contains(&format!("url = \"{}\"", relay.endpoint)),
        "{plain}"
    );

    let sre = stdout(&relay.success(&["client-config", "--profile", "sre"]));
    assert!(
        sre.contains(&format!("\"{}/sre\"", relay.endpoint)),
        "{sre}"
    );

    let union = stdout(&relay.success(&[
        "client-config",
        "--client",
        "claude",
        "--profile",
        "sre+analytics",
    ]));
    assert!(
        union.contains(&format!("\"{}/sre+analytics\"", relay.endpoint)),
        "{union}"
    );

    let desktop = stdout(&relay.success(&[
        "client-config",
        "--client",
        "claude-desktop",
        "--profile",
        "sre",
    ]));
    let value: serde_json::Value = serde_json::from_str(&desktop).expect("desktop JSON");
    let args = value["mcpServers"]["relay"]["args"]
        .as_array()
        .expect("args array");
    let tail: Vec<&str> = args[args.len() - 3..]
        .iter()
        .map(|arg| arg.as_str().expect("string arg"))
        .collect();
    assert_eq!(tail, ["stdio", "--profile", "sre"]);

    let err = failure(&relay, &["client-config", "--profile", "ops"]);
    assert!(err.contains("\"ops\""), "{err}");
    assert!(err.contains("analytics, sre"), "{err}");
}

async fn started_with_sre() -> Relay {
    let mut relay = relay_with_servers().await;
    relay.success(&["profile", "add", "sre", "signoz", "cloudflare:ec*"]);
    relay.start().await;
    relay
}

#[tokio::test]
async fn run_profile_hides_servers_outside_the_profile() {
    let relay = started_with_sre().await;

    let listed = stdout(&relay.success(&["run", "--profile", "sre"]));
    assert!(listed.contains("signoz"), "{listed}");
    assert!(listed.contains("cloudflare"), "{listed}");
    assert!(
        !listed.lines().any(|line| line.starts_with("stdio")),
        "{listed}"
    );

    let tools = stdout(&relay.success(&["run", "--profile", "sre", "cloudflare", "tools"]));
    assert!(tools.contains("echo"), "{tools}");
    assert!(!tools.contains("slow"), "{tools}");

    let unfiltered = stdout(&relay.success(&["run", "cloudflare", "tools"]));
    assert!(unfiltered.contains("slow"), "{unfiltered}");

    let output = relay
        .command()
        .args(["run", "--profile", "sre", "stdio", "tools"])
        .output()
        .expect("run executes");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown server stdio"));

    let output = relay
        .command()
        .args(["run", "--profile", "ops"])
        .output()
        .expect("run executes");
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("available profiles: sre"));
}

#[tokio::test]
async fn stdio_profile_lists_only_profile_tools() {
    let relay = started_with_sre().await;

    let mut cmd = tokio::process::Command::from(relay.command());
    cmd.args(["stdio", "--profile", "sre"]);
    let (transport, _) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::null())
        .spawn()
        .expect("bridge spawns");
    let client = ().serve(transport).await.expect("bridge connects");
    let mut names: Vec<String> = client
        .list_all_tools()
        .await
        .expect("tools")
        .into_iter()
        .map(|tool| tool.name.into())
        .collect();
    names.sort();
    assert!(names.contains(&"cloudflare__echo".to_owned()), "{names:?}");
    assert!(names.contains(&"signoz__slow".to_owned()), "{names:?}");
    assert!(
        names
            .iter()
            .all(|name| name == "cloudflare__echo" || name.starts_with("signoz__")),
        "{names:?}"
    );
    client.cancel().await.expect("bridge closes");

    let err = failure(&relay, &["stdio", "--server", "stdio", "--profile", "sre"]);
    assert!(err.contains("not in profile sre"), "{err}");
}

#[tokio::test]
async fn doctor_warns_about_globs_matching_no_tool() {
    let mut relay = relay_with_servers().await;
    relay.success(&["profile", "add", "sre", "signoz", "cloudflare:zzz_*"]);
    relay.start().await;

    let output = relay.success(&["doctor"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("profile sre entry cloudflare:zzz_* matches no tool"),
        "{err}"
    );
    assert!(stdout(&output).contains("cloudflare"));
}
