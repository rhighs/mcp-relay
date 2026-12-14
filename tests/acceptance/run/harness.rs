use std::io::Write;
use std::process::{Output, Stdio};

use crate::support::Relay;

pub(super) struct Run {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) fn run_with(relay: &Relay, args: &[&str], stdin: Option<&str>) -> Run {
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

pub(super) fn expect(relay: &Relay, args: &[&str], code: i32) -> Run {
    let result = run_with(relay, args, None);
    assert_eq!(result.code, code, "{args:?}: {}", result.stderr);
    result
}

pub(super) async fn started() -> Relay {
    let mut relay = Relay::with_stdio_fixture().await;
    relay.start().await;
    relay
}
