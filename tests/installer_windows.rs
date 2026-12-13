#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::Output;

use axum::extract::State;
use axum::http::StatusCode;
use sha2::{Digest, Sha256};

const ASSET: &str = if cfg!(target_arch = "aarch64") {
    "mcp-relay-windows-arm64.exe"
} else {
    "mcp-relay-windows-x86_64.exe"
};

struct Fixture {
    root: tempfile::TempDir,
    base: String,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("fixture directory is available");
        std::fs::create_dir(root.path().join("release")).expect("release directory is writable");
        std::fs::create_dir(root.path().join("install with spaces"))
            .expect("install directory is writable");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("release server binds");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("address is known")
        );
        let router = axum::Router::new()
            .route("/{file}", axum::routing::get(serve))
            .with_state(root.path().join("release"));
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("release server runs");
        });
        Self { root, base, server }
    }

    fn install(&self) -> PathBuf {
        self.root.path().join("install with spaces")
    }

    fn exe(&self) -> PathBuf {
        self.install().join("mcp-relay.exe")
    }

    fn release(&self, binary: &[u8], manifest: &str) {
        std::fs::write(self.root.path().join("release").join(ASSET), binary)
            .expect("asset is writable");
        std::fs::write(self.root.path().join("release/checksums.txt"), manifest)
            .expect("manifest is writable");
    }

    fn command(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new("powershell.exe");
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.ps1"))
            .env("MCP_RELAY_RELEASE_BASE_URL", &self.base)
            .env("MCP_RELAY_INSTALL_DIR", self.install())
            .env("MCP_RELAY_NO_PROMPT", "1")
            .env("MCP_RELAY_NO_MODIFY_PATH", "1");
        command
    }

    async fn run(&self) -> Output {
        self.command().output().await.expect("powershell runs")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn serve(
    State(dir): State<PathBuf>,
    axum::extract::Path(file): axum::extract::Path<String>,
) -> Result<Vec<u8>, StatusCode> {
    tokio::fs::read(dir.join(file))
        .await
        .map_err(|_| StatusCode::NOT_FOUND)
}

fn manifest(binary: &[u8]) -> String {
    format!("{:x}  {ASSET}\n", Sha256::digest(binary))
}

fn fixture_exe() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_mcp-relay"))
        .parent()
        .expect("binary directory exists")
        .join("examples/fixture.exe")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "installer failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn installer_preserves_old_binary_for_tampered_or_ambiguous_downloads() {
    let fixture = Fixture::new().await;
    std::fs::write(fixture.exe(), b"original").unwrap();
    for manifest in [
        format!("{}  {ASSET}\n", "0".repeat(64)),
        format!("{0}  {ASSET}\n{0}  {ASSET}\n", "a".repeat(64)),
    ] {
        fixture.release(b"new binary", &manifest);
        let output = fixture.run().await;
        assert!(
            !output.status.success(),
            "invalid downloads must not install"
        );
        assert_eq!(std::fs::read(fixture.exe()).unwrap(), b"original");
    }
}

#[tokio::test]
async fn installer_verifies_and_replaces_an_existing_binary() {
    let fixture = Fixture::new().await;
    std::fs::write(fixture.exe(), b"original").unwrap();
    fixture.release(b"new binary", &manifest(b"new binary"));
    assert_success(&fixture.run().await);
    assert_eq!(std::fs::read(fixture.exe()).unwrap(), b"new binary");
    assert_eq!(
        std::fs::read_dir(fixture.install()).unwrap().count(),
        1,
        "staging files must be cleaned up"
    );
}

#[tokio::test]
async fn installer_replaces_a_running_binary() {
    let fixture = Fixture::new().await;
    std::fs::copy(fixture_exe(), fixture.exe()).unwrap();
    let mut running = std::process::Command::new(fixture.exe())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    fixture.release(b"new binary", &manifest(b"new binary"));
    let output = fixture.run().await;
    let _ = running.kill();
    let _ = running.wait();
    assert_success(&output);
    assert_eq!(std::fs::read(fixture.exe()).unwrap(), b"new binary");
}

#[tokio::test]
async fn installer_runs_init_and_service_install_when_prompting() {
    let fixture = Fixture::new().await;
    let binary = std::fs::read(fixture_exe()).unwrap();
    fixture.release(&binary, &manifest(&binary));
    let log = fixture.root.path().join("setup.log");
    let output = fixture
        .command()
        .env_remove("MCP_RELAY_NO_PROMPT")
        .env("MCP_RELAY_TEST_LOG", &log)
        .output()
        .await
        .unwrap();
    assert_success(&output);
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "init\nservice install\n"
    );
}
