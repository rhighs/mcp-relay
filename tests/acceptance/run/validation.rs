use std::io::ErrorKind;
use std::net::TcpListener;

use super::harness::{expect, run_with, started};
use crate::support::Relay;

#[tokio::test]
async fn run_and_status_bypass_proxy_environment() {
    let relay = started().await;

    let proxy = TcpListener::bind("127.0.0.1:0").expect("proxy listener binds");
    proxy
        .set_nonblocking(true)
        .expect("proxy listener is nonblocking");
    let url = format!("http://{}", proxy.local_addr().expect("proxy address"));

    let proxied = |args: &[&str]| {
        let mut command = relay.command();
        for key in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            command.env(key, &url);
        }
        command
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .args(args)
            .output()
            .expect("command runs")
    };

    let tools = proxied(&["run", "stdio", "tools"]);
    assert_eq!(tools.status.code(), Some(0), "{tools:?}");

    let status = proxied(&["status"]);
    assert_eq!(status.status.code(), Some(0), "{status:?}");

    let accepted = proxy.accept().map(|_| ()).map_err(|err| err.kind());
    assert_eq!(
        accepted,
        Err(ErrorKind::WouldBlock),
        "the proxy saw a request"
    );
}

#[tokio::test]
async fn run_validates_every_call_and_fits_the_relay_body_limit() {
    let relay = started().await;

    let unknown = run_with(&relay, &["stdio", "call", "ecko", "-"], Some("{}"));
    assert_eq!(unknown.code, 2, "{}", unknown.stderr);
    assert!(
        unknown.stderr.contains("did you mean echo?"),
        "{}",
        unknown.stderr
    );

    let missing = expect(&relay, &["stdio", "call", "echo"], 2);
    assert!(
        missing.stderr.contains("missing required: --text"),
        "{}",
        missing.stderr
    );

    let prompt = expect(&relay, &["stdio", "prompt", "nope"], 2);
    assert!(
        prompt.stderr.contains("unknown prompt nope"),
        "{}",
        prompt.stderr
    );

    let body = format!("{{\"text\":\"{}\"}}", "a".repeat(1024 * 1024 - 64));
    let large = run_with(&relay, &["stdio", "call", "echo", "-"], Some(&body));
    assert_eq!(large.code, 2, "{}", large.stderr);
    assert!(large.stderr.contains("1 MiB"), "{}", large.stderr);
}

#[tokio::test]
async fn run_keeps_tool_flags_and_values_after_the_target() {
    let relay = started().await;

    let captured = expect(
        &relay,
        &["stdio", "call", "echo", "--json", "--text", "hi"],
        2,
    );
    assert!(
        captured.stderr.contains("unknown flag --json"),
        "{}",
        captured.stderr
    );

    let dashed = expect(&relay, &["stdio", "call", "echo", "--text", "-label"], 0);
    assert_eq!(dashed.stdout, "-label\n");

    let stray = expect(
        &relay,
        &["stdio", "call", "echo", "--text", "x", "stray-secret"],
        2,
    );
    assert!(!stray.stderr.contains("stray-secret"), "{}", stray.stderr);

    let zero = expect(&relay, &["--timeout", "0", "stdio", "tools"], 2);
    assert!(zero.stderr.starts_with("error: usage"), "{}", zero.stderr);

    expect(
        &relay,
        &["--timeout", "18446744073709551615", "stdio", "tools"],
        2,
    );

    let json = expect(&relay, &["--json", "--timeout", "0", "stdio", "tools"], 2);
    let json: serde_json::Value = serde_json::from_str(json.stderr.trim()).expect("JSON error");
    assert_eq!(json["error"]["kind"], "usage");
}

#[tokio::test]
async fn run_resolves_servers_named_like_ops() {
    let mut relay = Relay::with_stdio_fixture().await;
    let fixture = Relay::fixture_path();
    relay.success(&[
        "add",
        "call",
        "--command",
        fixture.to_str().expect("UTF-8 path"),
    ]);
    relay.start().await;

    let tools = expect(&relay, &["call", "tools"], 0).stdout;
    assert!(tools.contains("echo\t"), "{tools}");

    assert_eq!(
        expect(&relay, &["call", "call", "echo", "--text", "hi"], 0).stdout,
        "hi\n"
    );

    let op = expect(&relay, &["prompts"], 2);
    assert!(
        op.stderr.contains("name a server before the op"),
        "{}",
        op.stderr
    );
}

#[tokio::test]
async fn run_json_mode_reports_config_failures_as_json() {
    let relay = Relay::with_stdio_fixture().await;
    std::fs::write(relay.directory.path().join("config.toml"), "not = [toml")
        .expect("config is writable");

    let failure = expect(&relay, &["--json"], 1);
    let failure: serde_json::Value =
        serde_json::from_str(failure.stderr.trim()).expect("JSON error");
    assert_eq!(failure["error"]["kind"], "internal");
}
