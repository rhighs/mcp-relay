use std::io::Write;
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
    key_file: Option<PathBuf>,
    child: Option<Child>,
}

impl Relay {
    pub(crate) async fn new() -> Self {
        let directory = tempfile::tempdir().expect("temporary relay directory is created");
        let key = directory.path().join("key");
        let output = Command::new(env!("CARGO_BIN_EXE_mcp-relay"))
            .args(["keygen", "--out"])
            .arg(&key)
            .output()
            .expect("keygen command executes");
        assert!(
            output.status.success(),
            "keygen failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        Self::init(directory, Some(key))
    }

    pub(crate) async fn new_file() -> Self {
        let directory = tempfile::tempdir().expect("temporary relay directory is created");
        Self::init(directory, None)
    }

    fn init(directory: tempfile::TempDir, key_file: Option<PathBuf>) -> Self {
        let mut relay = Self {
            directory,
            endpoint: String::new(),
            token: String::new(),
            env: Vec::new(),
            key_file,
            child: None,
        };
        relay.success(&["init"]);

        let headers: serde_json::Value =
            serde_json::from_slice(&relay.success(&["credential-header"]).stdout)
                .expect("credential-header returns valid JSON");
        relay.token = headers["Authorization"]
            .as_str()
            .expect("credential-header includes Authorization string")
            .strip_prefix("Bearer ")
            .expect("Authorization header uses Bearer scheme")
            .into();

        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("loopback port is available")
            .local_addr()
            .expect("loopback listener has a local address")
            .port();
        let path = relay.directory.path().join("config.toml");
        let text = std::fs::read_to_string(&path)
            .expect("config.toml is readable")
            .replace("7811", &port.to_string())
            .replace("timeout_seconds = 60", "timeout_seconds = 2")
            .replace("concurrency = 32", "concurrency = 2");
        std::fs::write(path, text).expect("config.toml is writable");

        relay.endpoint = format!("http://127.0.0.1:{port}/mcp");
        relay
    }

    pub(crate) async fn with_stdio_fixture() -> Self {
        Self::with_stdio_args(&[]).await
    }

    pub(crate) async fn with_stdio_args(args: &[&str]) -> Self {
        let relay = Self::new().await;
        let fixture = Self::fixture_path();
        let mut command = vec![
            "add",
            "stdio",
            "--command",
            fixture.to_str().expect("fixture path is UTF-8"),
        ];

        if !args.is_empty() {
            command.push("--");
            command.extend_from_slice(args);
        }

        relay.success(&command);
        relay
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-relay"));
        command
            .env(
                "AMBIENT_SHOULD_NOT_REACH_UPSTREAM",
                "ambient-secret-fixture",
            )
            .env_remove("MCP_RELAY_VAULT")
            .env_remove("MCP_RELAY_VAULT_KEY_FILE");
        command.envs(self.env.iter().map(|(key, val)| (key, val)));
        command.arg("--home").arg(self.directory.path());
        if let Some(key) = &self.key_file {
            command.arg("--vault-key-file").arg(key);
        }
        command
    }

    pub(crate) fn success(&self, args: &[&str]) -> Output {
        let output = self
            .command()
            .args(args)
            .output()
            .expect("relay CLI command executes");
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    pub(crate) fn set_secret(&self, args: &[&str], secret: &str) {
        let mut child = self
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("auth set command spawns");
        child
            .stdin
            .take()
            .expect("stdin is piped")
            .write_all(secret.as_bytes())
            .expect("secret writes to stdin");
        let output = child.wait_with_output().expect("auth set completes");
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub(crate) fn add_http(&self, name: &str, endpoint: &str) {
        self.success(&["add", name, "--url", endpoint]);
    }

    pub(crate) async fn start(&mut self) {
        let log = std::fs::File::create(self.directory.path().join("daemon.log"))
            .expect("daemon log file is writable");

        self.child = Some(
            self.command()
                .arg("serve")
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .expect("relay daemon process spawns"),
        );

        let health = self.endpoint.replace("/mcp", "/health");
        let http = reqwest::Client::new();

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

            if http
                .get(&health)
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
            child.kill().expect("relay daemon process is killed");
            child.wait().expect("relay daemon process exits");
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

    #[cfg(unix)]
    pub(crate) fn sighup(&self) {
        let child = self.child.as_ref().expect("relay is running");
        let status = Command::new("kill")
            .args(["-HUP", &child.id().to_string()])
            .status()
            .expect("kill is available");
        assert!(status.success(), "SIGHUP delivery failed");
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

    pub(crate) async fn uncached_client(
        &self,
    ) -> rmcp::service::RunningService<rmcp::RoleClient, rmcp::model::ClientConfig> {
        let client = self.client().await;
        client
            .peer()
            .set_response_cache_config(rmcp::ClientCacheConfig::disabled())
            .await;
        client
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
            .expect("MCP client connects to relay")
    }

    pub(crate) fn fixture_path() -> PathBuf {
        Path::new(env!("CARGO_BIN_EXE_mcp-relay"))
            .parent()
            .expect("relay binary directory has a parent")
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
