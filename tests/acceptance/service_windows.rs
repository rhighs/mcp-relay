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
    let root = tempfile::tempdir().expect("local app data is available");
    let local = root.path().join("with spaces");
    std::fs::create_dir_all(&local).expect("spaced local app data is writable");

    let programs = local.join("Programs").join("mcp-relay");
    let definition = programs.join("mcp-relay-task.xml");

    success(&relay, &local, &["service", "install"]);
    assert!(definition.is_file());
    assert!(programs.join("mcp-relay.exe").is_file());

    let bytes = std::fs::read(&definition).expect("task definition is readable");
    let units: Vec<u16> = bytes[2..]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let xml = String::from_utf16(&units).expect("task definition is UTF-16");
    assert!(xml.contains("<RegistrationTrigger>"));
    assert!(xml.contains("<Command>&quot;"));
    assert!(xml.contains("<UserId>S-"));

    healthy(&relay, &local);

    success(&relay, &local, &["service", "restart"]);
    healthy(&relay, &local);

    success(&relay, &local, &["service", "uninstall"]);
    assert!(!definition.exists());

    let query = Command::new("schtasks")
        .args(["/Query", "/TN", "mcp-relay"])
        .output()
        .expect("schtasks runs");
    assert!(!query.status.success());
}
