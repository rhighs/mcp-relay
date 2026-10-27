//! Installer failure tests use a release courier fixture without changing real GitHub assets.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

fn write_executable(path: &Path, text: &str) {
    std::fs::write(path, text).expect("fixture script is writable");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("fixture script permissions are writable");
}

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("fixture directory is available");
    std::fs::create_dir(root.path().join("bin")).expect("fixture bin directory is writable");
    write_executable(
        &root.path().join("bin/gh"),
        r##"#!/bin/sh
case "$2" in
  */releases/latest) printf 'v0.2.0\t1\t2\n' ;;
  */releases/assets/1) cat "$FIXTURE_RELEASE/checksums.txt" ;;
  */releases/assets/2) cat "$FIXTURE_RELEASE/binary" ;;
  *) exit 3 ;;
esac
"##,
    );
    root
}

fn command(root: &Path) -> Command {
    let mut command = Command::new("bash");
    command.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"));
    command.env(
        "PATH",
        format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").expect("test has PATH")
        ),
    );
    command
        .env("FIXTURE_RELEASE", root)
        .env("MCP_RELAY_INSTALL_DIR", root.join("install with spaces"));
    command.env_remove("MCP_RELAY_VERSION");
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
    std::fs::write(root.path().join("binary"), b"new binary").unwrap();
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
        std::fs::write(root.path().join("checksums.txt"), manifest).unwrap();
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
    std::fs::write(root.path().join("binary"), binary).unwrap();
    let checksum = format!("{:x}", Sha256::digest(binary));
    std::fs::write(
        root.path().join("checksums.txt"),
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
