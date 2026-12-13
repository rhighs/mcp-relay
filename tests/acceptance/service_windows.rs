use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::support::Relay;

fn run(relay: &Relay, local: &Path, args: &[&str]) -> Output {
    relay
        .command()
        .env("LOCALAPPDATA", local)
        .args(args)
        .output()
        .expect("relay binary runs")
}

fn success(relay: &Relay, local: &Path, args: &[&str]) {
    let output = run(relay, local, args);
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn healthy(relay: &Relay, local: &Path) {
    let started = Instant::now();
    while !run(relay, local, &["status"]).status.success() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "service did not become healthy: {}",
            std::fs::read_to_string(relay.directory.path().join("service.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[tokio::test]
#[ignore = "registers a real scheduled task; run manually on Windows only"]
async fn windows_service_install_restart_uninstall() {
    let relay = Relay::new().await;
    let local = tempfile::tempdir().expect("local app data is available");
    let programs = local.path().join("Programs").join("mcp-relay");
    let definition = programs.join("mcp-relay-task.xml");
    success(&relay, local.path(), &["service", "install"]);
    assert!(definition.is_file());
    assert!(programs.join("mcp-relay.exe").is_file());
    healthy(&relay, local.path());
    success(&relay, local.path(), &["service", "restart"]);
    healthy(&relay, local.path());
    success(&relay, local.path(), &["service", "uninstall"]);
    assert!(!definition.exists());
    let query = Command::new("schtasks")
        .args(["/Query", "/TN", "mcp-relay"])
        .output()
        .expect("schtasks runs");
    assert!(!query.status.success());
}
