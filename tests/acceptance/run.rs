use std::io::Write;
use std::process::{Output, Stdio};

use rmcp::model::{
    CallToolResult, CompleteResult, GetPromptResult, ListToolsResult, ReadResourceResult,
    ResourceContents, Tool,
};

use crate::support::{Relay, fixture::DOCUMENT};

const WRAPPED_DOCUMENT: &str = "mcp-relay://stdio/?uri=fixture%3A%2F%2Fdocument%3Fx%3D1";

const OTHER_DOCUMENT: &str = "mcp-relay://other/?uri=fixture%3A%2F%2Fdocument%3Fx%3D1";

pub(crate) struct Run {
    pub(crate) code: i32,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

pub(crate) fn run_with(relay: &Relay, args: &[&str], stdin: Option<&str>) -> Run {
    let mut child = relay
        .command()
        .arg("run")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run spawns");
    let mut input = child.stdin.take().expect("stdin is piped");
    if let Some(text) = stdin {
        input
            .write_all(text.as_bytes())
            .expect("stdin accepts the body");
    }
    drop(input);
    let Output {
        status,
        stdout,
        stderr,
    } = child.wait_with_output().expect("run exits");
    let result = Run {
        code: status.code().expect("run exits with a code"),
        stdout: String::from_utf8(stdout).expect("stdout is UTF-8"),
        stderr: String::from_utf8(stderr).expect("stderr is UTF-8"),
    };
    assert!(
        !result.stdout.contains(&relay.token) && !result.stderr.contains(&relay.token),
        "the relay bearer never reaches output"
    );
    result
}

fn run(relay: &Relay, args: &[&str]) -> Run {
    run_with(relay, args, None)
}

pub(crate) fn expect(relay: &Relay, args: &[&str], code: i32) -> Run {
    let result = run(relay, args);
    assert_eq!(result.code, code, "{args:?}: {}", result.stderr);
    result
}

pub(crate) async fn started() -> Relay {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    relay
}

#[tokio::test]
async fn run_discovers_servers_and_lists_their_catalogues() {
    let relay = started().await;
    assert_eq!(expect(&relay, &[], 0).stdout, "stdio\tstdio\n");
    let tools = expect(&relay, &["stdio", "tools"], 0).stdout;
    assert!(
        tools.contains("echo\ttext\tAcceptance fixture\n"),
        "{tools}"
    );
    assert!(!tools.contains("stdio__"), "prefixes are stripped");
    let tool: Tool = serde_json::from_str(&expect(&relay, &["stdio", "tools", "echo"], 0).stdout)
        .expect("one tool object");
    assert_eq!(tool.input_schema["required"], serde_json::json!(["text"]));
    let overview = expect(&relay, &["stdio"], 0).stdout;
    for heading in ["# tools\n", "# prompts\ngreet\tname\t", "# resources\n"] {
        assert!(overview.contains(heading), "{overview}");
    }
    assert_eq!(
        expect(&relay, &["stdio", "resources"], 0).stdout,
        format!("{DOCUMENT}\tdocument\t\n")
    );
    assert_eq!(
        expect(&relay, &["stdio", "resources/templates/list"], 0).stdout,
        "fixture://items/{id}\titem\t\n"
    );
    let unknown = expect(&relay, &["stdi", "tools"], 2);
    assert!(
        unknown.stderr.contains("did you mean stdio?"),
        "{}",
        unknown.stderr
    );
}

#[tokio::test]
async fn run_calls_tools_from_flags_bodies_and_stdin() {
    let relay = started().await;
    assert_eq!(
        expect(&relay, &["stdio", "call", "echo", "--text", "hi"], 0).stdout,
        "hi\n"
    );
    let merged = expect(
        &relay,
        &[
            "stdio",
            "call",
            "echo",
            r#"{"text":"body"}"#,
            "--text",
            "flag",
        ],
        0,
    );
    assert_eq!(merged.stdout, "flag\n");
    let piped = run_with(
        &relay,
        &["stdio", "tools/call", "echo", "-"],
        Some(r#"{"text":"piped"}"#),
    );
    assert_eq!((piped.code, piped.stdout.as_str()), (0, "piped\n"));
    let help = expect(&relay, &["stdio", "call", "echo", "--help"], 0).stdout;
    assert!(
        help.contains("--text <string>") && help.contains("[required]"),
        "{help}"
    );
    let missing = expect(&relay, &["stdio", "call", "echo", "{}"], 2);
    assert!(
        missing.stderr.contains("missing required: --text"),
        "{}",
        missing.stderr
    );
    let unknown = expect(&relay, &["stdio", "call", "ecko", "--text", "hi"], 2);
    assert!(
        unknown.stderr.contains("did you mean echo?"),
        "{}",
        unknown.stderr
    );
    let failed = expect(&relay, &["stdio", "call", "failure"], 3);
    assert_eq!(failed.stdout, "intentional tool failure\n");
    let slow = expect(&relay, &["--timeout", "1", "stdio", "call", "slow"], 5);
    assert!(
        slow.stderr.starts_with("error: transient"),
        "{}",
        slow.stderr
    );
    let rejected = expect(
        &relay,
        &["stdio", "call", "echo", r#"{"invalid":true,"text":"x"}"#],
        4,
    );
    assert!(
        rejected
            .stderr
            .starts_with("error: rejected (-32602): fixture rejected"),
        "{}",
        rejected.stderr
    );
    let empty = expect(&relay, &["stdio", "call", "echo", "-"], 2);
    assert!(
        empty.stderr.contains("body is not valid JSON"),
        "{}",
        empty.stderr
    );
}

#[tokio::test]
async fn run_gets_prompts_completes_and_reads_resources() {
    let relay = started().await;
    let prompt = expect(&relay, &["stdio", "prompt", "greet", "--name", "x"], 0).stdout;
    assert!(prompt.starts_with("user: Hello x\n"), "{prompt}");
    assert_eq!(
        expect(&relay, &["stdio", "complete", "greet", "name", "a"], 0).stdout,
        "alice\n"
    );
    assert_eq!(
        expect(
            &relay,
            &["stdio", "complete", "fixture://items/{id}", "id", "1"],
            0
        )
        .stdout,
        "1\n"
    );
    let expected = format!("fixture document {DOCUMENT}\n");
    assert_eq!(
        expect(&relay, &["stdio", "read", DOCUMENT], 0).stdout,
        expected
    );
    assert_eq!(
        expect(&relay, &["stdio", "read", WRAPPED_DOCUMENT], 0).stdout,
        expected
    );
    let mismatch = expect(&relay, &["stdio", "read", OTHER_DOCUMENT], 2);
    assert!(
        mismatch.stderr.contains("server other"),
        "{}",
        mismatch.stderr
    );
}

#[tokio::test]
async fn run_json_mode_prints_rmcp_types_and_json_errors() {
    let relay = started().await;
    let call: CallToolResult = serde_json::from_str(
        &expect(
            &relay,
            &["--json", "stdio", "call", "echo", "--text", "hi"],
            0,
        )
        .stdout,
    )
    .expect("CallToolResult");
    assert_eq!(call.is_error, Some(false));
    let tools: ListToolsResult =
        serde_json::from_str(&expect(&relay, &["stdio", "--json", "tools"], 0).stdout)
            .expect("ListToolsResult");
    assert!(tools.tools.iter().any(|tool| tool.name == "echo"));
    let prompt: GetPromptResult = serde_json::from_str(
        &expect(
            &relay,
            &["--json", "stdio", "prompt", "greet", "--name", "x"],
            0,
        )
        .stdout,
    )
    .expect("GetPromptResult");
    assert!(!prompt.messages.is_empty());
    let read: ReadResourceResult =
        serde_json::from_str(&expect(&relay, &["--json", "stdio", "read", DOCUMENT], 0).stdout)
            .expect("ReadResourceResult");
    let ResourceContents::TextResourceContents { uri, .. } = &read.contents[0] else {
        panic!("text contents");
    };
    assert_eq!(uri, DOCUMENT, "content URIs are unwrapped");
    let complete: CompleteResult = serde_json::from_str(
        &expect(
            &relay,
            &["--json", "stdio", "complete", "greet", "name", "b"],
            0,
        )
        .stdout,
    )
    .expect("CompleteResult");
    assert_eq!(complete.completion.values, ["bob"]);
    let error = expect(&relay, &["--json", "stdio", "call", "nope", "--x", "1"], 2);
    let error: serde_json::Value = serde_json::from_str(error.stderr.trim()).expect("JSON error");
    assert_eq!(error["error"]["exit"], 2);
    assert_eq!(error["error"]["kind"], "usage");
}

#[tokio::test]
async fn run_reports_a_stopped_relay_as_unreachable() {
    let relay = Relay::with_stdio_fixture().await;
    let down = expect(&relay, &["stdio", "tools"], 6);
    assert!(
        down.stderr
            .contains("relay unreachable; run mcp-relay serve or mcp-relay service install"),
        "{}",
        down.stderr
    );
}
