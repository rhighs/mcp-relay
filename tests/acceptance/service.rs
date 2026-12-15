use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Output;

use crate::support::Relay;

const FAKE_SERVICE_MANAGER: &str = "#!/bin/sh\nprintf '%s %s\\n' \"${0##*/}\" \"$*\" >> \"$MCP_RELAY_FAKE_LOG\"\ncase \"$*\" in\n  bootout*|*disable*) exit 1 ;;\nesac\nif [ \"${0##*/}\" = id ]; then\n  printf '501\\n'\nfi\n";

struct FakeSystem {
    root: tempfile::TempDir,
}

impl FakeSystem {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("fake system directory is available");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(root.path().join("home")).expect("fake home is writable");
        std::fs::create_dir(&bin).expect("fake bin is writable");

        for tool in ["launchctl", "systemctl", "id"] {
            let path = bin.join(tool);
            std::fs::write(&path, FAKE_SERVICE_MANAGER).expect("fake tool is writable");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("fake tool is executable");
        }

        Self { root }
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn definition(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.home()
                .join("Library/LaunchAgents/to.superaligned.mcp-relay.plist")
        } else {
            self.home().join(".config/systemd/user/mcp-relay.service")
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.root.path().join("calls.log")).unwrap_or_default()
    }

    fn run(&self, relay: &Relay, args: &[&str]) -> Output {
        let mut command = relay.command();
        command
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", self.root.path().join("bin"))
            .env("MCP_RELAY_FAKE_LOG", self.root.path().join("calls.log"))
            .args(args)
            .output()
            .expect("relay binary runs")
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn position(log: &str, call: &str) -> usize {
    log.find(call)
        .unwrap_or_else(|| panic!("missing {call:?} in {log}"))
}

#[tokio::test]
async fn service_install_restarts_a_running_service() {
    let mut relay = Relay::new().await;
    relay.start().await;

    let system = FakeSystem::new();
    assert_success(&system.run(&relay, &["service", "install"]));

    let log = system.log();
    if cfg!(target_os = "macos") {
        assert!(
            position(&log, "launchctl bootout") < position(&log, "launchctl bootstrap"),
            "{log}"
        );
    } else {
        assert!(
            position(&log, "systemctl --user daemon-reload")
                < position(&log, "systemctl --user restart mcp-relay.service"),
            "{log}"
        );
    }

    let definition = std::fs::read_to_string(system.definition()).unwrap();
    assert!(definition.contains(&*relay.directory.path().join("key").to_string_lossy()));
    assert!(system.home().join(".local/bin/mcp-relay").is_file());
}

#[tokio::test]
async fn service_uninstall_removes_the_definition_when_the_job_is_not_loaded() {
    let relay = Relay::new().await;
    let system = FakeSystem::new();
    std::fs::create_dir_all(system.definition().parent().unwrap()).unwrap();
    std::fs::write(system.definition(), "stale").unwrap();

    assert_success(&system.run(&relay, &["service", "uninstall"]));
    assert!(!system.definition().exists());

    assert_success(&system.run(&relay, &["service", "uninstall"]));
    if cfg!(target_os = "linux") {
        assert!(system.log().contains("systemctl --user daemon-reload"));
    }
}

#[tokio::test]
async fn service_restart_does_not_require_config_in_default_home() {
    let system = FakeSystem::new();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_mcp-relay"))
        .env_clear()
        .env("HOME", system.home())
        .env("PATH", system.root.path().join("bin"))
        .env("MCP_RELAY_FAKE_LOG", system.root.path().join("calls.log"))
        .args(["service", "restart"])
        .output()
        .expect("relay binary runs");
    assert_success(&output);

    let log = system.log();
    if cfg!(target_os = "macos") {
        assert!(
            log.contains("launchctl kickstart -k gui/501/to.superaligned.mcp-relay"),
            "{log}"
        );
    } else {
        assert!(
            log.contains("systemctl --user restart mcp-relay.service"),
            "{log}"
        );
    }
}

#[tokio::test]
async fn service_install_default_file_mode_works_without_a_vault_key_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let bin = env!("CARGO_BIN_EXE_mcp-relay");

    let init = std::process::Command::new(bin)
        .env_remove("MCP_RELAY_VAULT_KEY_FILE")
        .env_remove("MCP_RELAY_VAULT")
        .arg("--home")
        .arg(home)
        .arg("init")
        .output()
        .unwrap();
    assert_success(&init);

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg_path = home.join("config.toml");
    let cfg_text = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("7811", &port.to_string());
    std::fs::write(&cfg_path, cfg_text).unwrap();

    let mut server = std::process::Command::new(bin)
        .env_remove("MCP_RELAY_VAULT_KEY_FILE")
        .env_remove("MCP_RELAY_VAULT")
        .arg("--home")
        .arg(home)
        .arg("serve")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let system = FakeSystem::new();
    let output = std::process::Command::new(bin)
        .env_clear()
        .env("HOME", system.home())
        .env("PATH", system.root.path().join("bin"))
        .env("MCP_RELAY_FAKE_LOG", system.root.path().join("calls.log"))
        .arg("--home")
        .arg(home)
        .args(["service", "install"])
        .output()
        .unwrap();

    let _ = server.kill();
    let _ = server.wait();

    assert_success(&output);
    let definition = std::fs::read_to_string(system.definition()).unwrap();
    assert!(!definition.contains("--vault-key-file"));
    assert!(definition.contains("serve"));
}
