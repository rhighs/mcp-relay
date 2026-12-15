#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("fixture directory is available");
    std::fs::create_dir(root.path().join("release"))
        .expect("fixture release directory is writable");
    root
}

fn command(root: &Path) -> Command {
    let mut command = Command::new("sh");
    command.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"));
    command
        .env(
            "MCP_RELAY_RELEASE_BASE_URL",
            format!("file://{}", root.join("release").display()),
        )
        .env("MCP_RELAY_INSTALL_DIR", root.join("install with spaces"))
        .env("MCP_RELAY_NO_PROMPT", "1");
    command
}

fn asset() -> String {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };

    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };

    format!("mcp-relay-{os}-{arch}")
}

#[test]
fn installer_preserves_old_binary_for_tampered_or_ambiguous_downloads() {
    let root = fixture();
    let destination = root.path().join("install with spaces");
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(destination.join("mcp-relay"), b"original").unwrap();
    std::fs::write(root.path().join("release").join(asset()), b"new binary").unwrap();

    for manifest in [
        format!("{}  {}\n", "0".repeat(64), asset()),
        format!(
            "{}  {}\n{}  {}\n",
            "a".repeat(64),
            asset(),
            "a".repeat(64),
            asset()
        ),
    ] {
        std::fs::write(root.path().join("release/checksums.txt"), manifest).unwrap();
        let output = command(root.path()).output().unwrap();
        assert!(
            !output.status.success(),
            "invalid downloads must not install"
        );
        assert_eq!(
            std::fs::read(destination.join("mcp-relay")).unwrap(),
            b"original"
        );
    }
}

#[test]
fn installer_verifies_and_atomically_replaces_an_existing_binary() {
    let root = fixture();
    let destination = root.path().join("install with spaces");
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(destination.join("mcp-relay"), b"original").unwrap();

    let binary = b"#!/bin/sh\nprintf 'fixture binary\\n'\n";
    std::fs::write(root.path().join("release").join(asset()), binary).unwrap();
    let checksum = format!("{:x}", Sha256::digest(binary));
    std::fs::write(
        root.path().join("release/checksums.txt"),
        format!("{checksum}  {}\n", asset()),
    )
    .unwrap();

    let output = command(root.path()).output().unwrap();
    assert!(
        output.status.success(),
        "installer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        std::fs::read(destination.join("mcp-relay")).unwrap(),
        binary
    );
    assert_eq!(
        std::fs::metadata(destination.join("mcp-relay"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        std::fs::read_dir(destination).unwrap().count(),
        1,
        "staging files must be cleaned up"
    );
}

#[test]
fn installer_removes_its_temp_directory_before_handing_over_to_service_install() {
    let root = fixture();
    let temp = root.path().join("tmp");
    std::fs::create_dir(&temp).unwrap();
    let log = root.path().join("setup.log");

    let binary = b"#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$MCP_RELAY_TEST_LOG\"\n";
    std::fs::write(root.path().join("release").join(asset()), binary).unwrap();
    let checksum = format!("{:x}", Sha256::digest(binary));
    std::fs::write(
        root.path().join("release/checksums.txt"),
        format!("{checksum}  {}\n", asset()),
    )
    .unwrap();

    let output = command(root.path())
        .env_remove("MCP_RELAY_NO_PROMPT")
        .env("MCP_RELAY_VAULT_KEY_FILE", root.path().join("key"))
        .env("MCP_RELAY_TEST_LOG", &log)
        .env("TMPDIR", &temp)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "installer failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "init\nservice install\n"
    );
    assert_eq!(
        std::fs::read_dir(&temp).unwrap().count(),
        0,
        "the download directory must not outlive the installer"
    );
}

#[test]
fn installer_defaults_to_file_mode_and_supports_vault_flag_and_env() {
    for (mode, expected_log) in [
        ("default", "init\nservice install\n"),
        ("flag", "init --vault\nservice install\n"),
        ("env", "init --vault\nservice install\n"),
    ] {
        let root = fixture();
        let log = root.path().join("setup.log");

        let binary = b"#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$MCP_RELAY_TEST_LOG\"\n";
        std::fs::write(root.path().join("release").join(asset()), binary).unwrap();
        let checksum = format!("{:x}", Sha256::digest(binary));
        std::fs::write(
            root.path().join("release/checksums.txt"),
            format!("{checksum}  {}\n", asset()),
        )
        .unwrap();

        let mut cmd = command(root.path());
        cmd.env_remove("MCP_RELAY_NO_PROMPT")
            .env_remove("MCP_RELAY_VAULT")
            .env("MCP_RELAY_TEST_LOG", &log);
        if mode == "default" {
            cmd.env_remove("MCP_RELAY_VAULT_KEY_FILE");
        } else {
            cmd.env("MCP_RELAY_VAULT_KEY_FILE", root.path().join("key"));
            if mode == "flag" {
                cmd.arg("--vault");
            } else {
                cmd.env("MCP_RELAY_VAULT", "1");
            }
        }

        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "installer ({mode}) failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap(), expected_log);
    }
}

#[test]
fn installer_rejects_unknown_flags() {
    let root = fixture();
    let output = command(root.path()).arg("--unknown").output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Unknown option"));
}
