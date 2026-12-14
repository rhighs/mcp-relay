use rmcp::model::{
    CallToolResult, CompleteResult, GetPromptResult, ListToolsResult, ReadResourceResult,
    ResourceContents, Tool,
};

use super::harness::{expect, run_with, started};
use crate::support::{DOCUMENT, Relay, WRAPPED_DOCUMENT};

const OTHER_DOCUMENT: &str = "mcp-relay://other/?uri=fixture%3A%2F%2Fdocument%3Fx%3D1";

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
