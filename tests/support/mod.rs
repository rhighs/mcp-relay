pub(crate) mod fixture;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientLifecycleMode, ClientServiceExt};

pub(crate) struct Relay {
    pub directory: tempfile::TempDir,
    pub endpoint: String,
    pub token: String,
    pub env: Vec<(&'static str, std::ffi::OsString)>,
    child: Option<Child>,
}

impl Relay {
    pub(crate) async fn new() -> Self {
        let directory = tempfile::tempdir().expect("acceptance fixture setup succeeds");
        let key = directory.path().join("key");
        let output = Command::new(env!("CARGO_BIN_EXE_mcp-relay"))
            .args(["keygen", "--out"])
            .arg(&key)
            .output()
            .expect("acceptance fixture setup succeeds");
        assert!(
            output.status.success(),
            "keygen failed: {:?}",
            output.stderr
        );
        let mut relay = Self {
            directory,
            endpoint: String::new(),
            token: String::new(),
            env: Vec::new(),
            child: None,
        };
        relay.success(&["init"]);
        let headers: serde_json::Value =
            serde_json::from_slice(&relay.success(&["credential-header"]).stdout)
                .expect("acceptance fixture setup succeeds");
        relay.token = headers["Authorization"]
            .as_str()
            .expect("acceptance fixture setup succeeds")
            .strip_prefix("Bearer ")
            .expect("acceptance fixture setup succeeds")
            .into();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("acceptance fixture setup succeeds")
            .local_addr()
            .expect("acceptance fixture setup succeeds")
            .port();
        let path = relay.directory.path().join("config.toml");
        let text = std::fs::read_to_string(&path)
            .expect("acceptance fixture setup succeeds")
            .replace("7811", &port.to_string())
            .replace("timeout_seconds = 60", "timeout_seconds = 2")
            .replace("concurrency = 32", "concurrency = 2");
        std::fs::write(path, text).expect("acceptance fixture setup succeeds");
        relay.endpoint = format!("http://127.0.0.1:{port}/mcp");
        relay
    }

    pub(crate) async fn with_stdio_fixture() -> Self {
        let relay = Self::new().await;
        let fixture = Self::fixture_path();
        relay.success(&[
            "add",
            "stdio",
            "--command",
            fixture.to_str().expect("fixture path is UTF-8"),
        ]);
        relay
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-relay"));
        command.env(
            "AMBIENT_SHOULD_NOT_REACH_UPSTREAM",
            "ambient-secret-fixture",
        );
        command.envs(self.env.iter().map(|(key, val)| (key, val)));
        command
            .arg("--home")
            .arg(self.directory.path())
            .arg("--vault-key-file")
            .arg(self.directory.path().join("key"));
        command
    }

    pub(crate) fn success(&self, args: &[&str]) -> Output {
        let output = self
            .command()
            .args(args)
            .output()
            .expect("acceptance fixture setup succeeds");
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    pub(crate) fn add_http(&self, name: &str, endpoint: &str) {
        self.success(&["add", name, "--url", endpoint]);
    }

    pub(crate) async fn start(&mut self) {
        self.child = Some(
            self.command()
                .arg("serve")
                .stdout(Stdio::null())
                .stderr(
                    std::fs::File::create(self.directory.path().join("daemon.log"))
                        .expect("fixture log is writable"),
                )
                .spawn()
                .expect("acceptance fixture setup succeeds"),
        );
        for _ in 0..400 {
            if let Some(status) = self
                .child
                .as_mut()
                .and_then(|child| child.try_wait().ok().flatten())
            {
                panic!(
                    "relay exited with {status}: {}",
                    std::fs::read_to_string(self.directory.path().join("daemon.log"))
                        .unwrap_or_default()
                );
            }
            if reqwest::Client::new()
                .get(self.endpoint.replace("/mcp", "/health"))
                .bearer_auth(&self.token)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("relay did not become healthy");
    }

    pub(crate) fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().expect("acceptance fixture setup succeeds");
            child.wait().expect("acceptance fixture setup succeeds");
        }
    }

    #[cfg(unix)]
    pub(crate) fn terminate(&mut self) -> Child {
        let child = self.child.take().expect("relay is running");
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .expect("kill is available");
        assert!(status.success(), "SIGTERM delivery failed");
        child
    }

    pub(crate) async fn client(
        &self,
    ) -> rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig> {
        self.client_with(
            rmcp::model::ClientConfig::default()
                .with_protocol_version(rmcp::model::ProtocolVersion::V_2026_07_28),
        )
        .await
    }

    pub(crate) async fn client_with<S: rmcp::ClientHandler>(
        &self,
        handler: S,
    ) -> rmcp::service::RunningService<rmcp::RoleClient, S> {
        let transport = StreamableHttpClientTransport::with_client(
            reqwest::Client::new(),
            StreamableHttpClientTransportConfig::with_uri(self.endpoint.clone())
                .auth_header(&self.token),
        );
        handler
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .expect("acceptance fixture setup succeeds")
    }

    pub(crate) fn fixture_path() -> PathBuf {
        Path::new(env!("CARGO_BIN_EXE_mcp-relay"))
            .parent()
            .expect("acceptance fixture setup succeeds")
            .join(format!("examples/fixture{}", std::env::consts::EXE_SUFFIX))
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
