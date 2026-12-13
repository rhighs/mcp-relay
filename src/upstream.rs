use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rmcp::service::{Peer, RoleClient, RunningService};
use rmcp::transport::auth::{AuthClient, AuthorizationManager};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientLifecycleMode, ClientServiceExt};
use tokio::sync::Mutex;

use crate::config::{Auth, Upstream};
use crate::progress::{Progress, UpstreamClient};
use crate::storage::Credentials;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(not(windows))]
const RUNTIME_ENV: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG"];

#[cfg(windows)]
const RUNTIME_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
];

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

type Running = RunningService<RoleClient, UpstreamClient>;

#[derive(Debug)]
pub(crate) struct Connection {
    config: Upstream,
    progress: Progress,
    running: Mutex<Option<Running>>,
}

impl Connection {
    pub(crate) fn new(config: Upstream) -> Self {
        Self {
            config,
            progress: Progress::default(),
            running: Mutex::new(None),
        }
    }

    pub(crate) fn progress(&self) -> &Progress {
        &self.progress
    }

    pub(crate) async fn peer(
        self: &Arc<Self>,
        vault: &crate::vault::Vault,
        name: &str,
    ) -> Result<Peer<RoleClient>> {
        let connection = Arc::clone(self);
        let vault = vault.clone();
        let name = name.to_owned();
        tokio::spawn(async move { connection.establish(&vault, &name).await })
            .await
            .context("upstream connect task failed")?
    }

    async fn establish(&self, vault: &crate::vault::Vault, name: &str) -> Result<Peer<RoleClient>> {
        let mut running = self.running.lock().await;
        if let Some(client) = running
            .as_ref()
            .filter(|client| !client.is_closed() && !client.peer().is_transport_closed())
        {
            return Ok(client.peer().clone());
        }
        if let Some(old) = running.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), old.cancel()).await;
        }
        let handler = UpstreamClient {
            info: client_config(),
            progress: self.progress.clone(),
        };
        let client =
            tokio::time::timeout(CONNECT_TIMEOUT, connect(&self.config, vault, name, handler))
                .await
                .with_context(|| format!("connect upstream {name} timed out"))?
                .with_context(|| format!("connect upstream {name}"))?;
        client
            .peer()
            .set_response_cache_config(rmcp::ClientCacheConfig::disabled())
            .await;
        let peer = client.peer().clone();
        *running = Some(client);
        Ok(peer)
    }

    pub(crate) async fn close(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            if let Some(client) = self.running.lock().await.take() {
                let _ = client.cancel().await;
            }
        })
        .await;
    }
}

pub(crate) async fn connect<S: rmcp::ClientHandler>(
    config: &Upstream,
    vault: &crate::vault::Vault,
    name: &str,
    handler: S,
) -> Result<RunningService<RoleClient, S>> {
    match config {
        Upstream::Stdio { command, args } => {
            #[cfg(windows)]
            let mut process = {
                let mut process = tokio::process::Command::new(resolve(
                    command,
                    std::env::var_os("PATH").as_deref(),
                    std::env::var_os("PATHEXT").as_deref(),
                ));
                process.creation_flags(CREATE_NO_WINDOW);
                process
            };
            #[cfg(not(windows))]
            let mut process = tokio::process::Command::new(command);
            process.args(args).kill_on_drop(true).env_clear();
            for key in RUNTIME_ENV {
                if let Some(value) = std::env::var_os(key) {
                    process.env(key, value);
                }
            }
            if let Some(bytes) = vault.read(name, &config.binding(name)?).await? {
                let variables: std::collections::BTreeMap<String, String> =
                    serde_json::from_slice(&bytes)?;
                for (key, value) in variables {
                    crate::credentials::valid_env_name(&key)?;
                    process.env(key, value);
                }
            }
            let (transport, _) = TokioChildProcess::builder(process)
                .stderr(std::process::Stdio::null())
                .spawn()?;
            Ok(handler.serve_with_lifecycle(transport, lifecycle()).await?)
        }
        Upstream::Http { url, auth } => {
            let http = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?;
            let mut transport = StreamableHttpClientTransportConfig::with_uri(url.clone());
            if *auth == Auth::Bearer {
                let bytes = vault
                    .read(name, &format!("{name}|{url}"))
                    .await?
                    .context("missing bearer credential; run auth set")?;
                let token = std::str::from_utf8(&bytes)?.trim();
                if token.is_empty() || token.chars().any(char::is_control) {
                    bail!("invalid bearer credential");
                }
                transport.auth_header = Some(token.to_owned());
            }
            let mut authorization = AuthorizationManager::new(url).await?;
            authorization.set_credential_store(Credentials::new(vault.clone(), name, url));
            if *auth == Auth::Oauth {
                if !authorization.initialize_from_store().await? {
                    bail!("run auth login for {name}");
                }
                let client = AuthClient::new(http, authorization);
                let transport = StreamableHttpClientTransport::with_client(client, transport);
                return Ok(handler.serve_with_lifecycle(transport, lifecycle()).await?);
            }
            Ok(handler
                .serve_with_lifecycle(
                    StreamableHttpClientTransport::with_client(http, transport),
                    lifecycle(),
                )
                .await?)
        }
    }
}

#[cfg(windows)]
fn resolve(
    command: &str,
    path: Option<&std::ffi::OsStr>,
    pathext: Option<&std::ffi::OsStr>,
) -> std::path::PathBuf {
    let exts: Vec<String> = if std::path::Path::new(command).extension().is_some() {
        vec![String::new()]
    } else {
        pathext
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or(".COM;.EXE;.BAT;.CMD")
            .split(';')
            .filter(|ext| !ext.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let dirs: Vec<std::path::PathBuf> = if command.contains(['\\', '/']) {
        vec![std::path::PathBuf::new()]
    } else {
        path.map(|path| std::env::split_paths(path).collect())
            .unwrap_or_default()
    };
    dirs.iter()
        .flat_map(|dir| {
            exts.iter()
                .map(move |ext| dir.join(format!("{command}{ext}")))
        })
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from(command))
}

pub(crate) type Connections = std::collections::BTreeMap<String, Arc<Connection>>;

pub(crate) fn client_config() -> rmcp::model::ClientConfig {
    rmcp::model::ClientConfig::new(
        rmcp::model::ClientCapabilities::default(),
        rmcp::model::Implementation::new("mcp-relay", env!("CARGO_PKG_VERSION")),
    )
    .with_protocol_version(rmcp::model::ProtocolVersion::V_2026_07_28)
}

pub(crate) fn lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
        legacy_version: Some(rmcp::model::ProtocolVersion::V_2025_11_25),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn resolve_walks_path_in_pathext_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tool.cmd"), b"").unwrap();
        std::fs::write(dir.path().join("tool.exe"), b"").unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(
            resolve("tool", Some(&path), Some(".EXE;.CMD".as_ref())),
            dir.path().join("tool.EXE")
        );
        assert_eq!(
            resolve("tool", Some(&path), Some(".CMD;.EXE".as_ref())),
            dir.path().join("tool.CMD")
        );
        assert_eq!(
            resolve("tool.cmd", Some(&path), None),
            dir.path().join("tool.cmd")
        );
        let direct = dir.path().join("tool");
        assert_eq!(
            resolve(direct.to_str().unwrap(), None, None),
            direct.with_extension("EXE")
        );
        assert_eq!(
            resolve("missing", Some(&path), None),
            std::path::PathBuf::from("missing")
        );
    }
}
