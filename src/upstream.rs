use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rmcp::model::{
    ClientCapabilities, ClientConfig, ElicitationCapability, ErrorCode, FormElicitationCapability,
    Implementation, ProtocolVersion, UrlElicitationCapability,
};
use rmcp::service::{ClientInitializeError, Peer, RoleClient, RunningService};
use rmcp::transport::auth::{AuthClient, AuthorizationManager};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientLifecycleMode, ClientServiceExt};
use tokio::sync::Mutex;

use crate::config::{Auth, Upstream};
use crate::progress::{Inbox, Progress, UpstreamClient};
use crate::storage::Credentials;

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

const DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);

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
    inbox: Inbox,
    running: Mutex<Option<Running>>,
}

impl Connection {
    pub(crate) fn new(config: Upstream) -> Self {
        Self {
            config,
            progress: Progress::default(),
            inbox: Inbox::default(),
            running: Mutex::new(None),
        }
    }

    pub(crate) fn progress(&self) -> &Progress {
        &self.progress
    }

    pub(crate) fn inbox(&self) -> &Inbox {
        &self.inbox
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
            inbox: self.inbox.clone(),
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

pub(crate) trait Handler: rmcp::ClientHandler + Clone {
    fn for_legacy(self) -> Self;
}

impl Handler for ClientConfig {
    fn for_legacy(self) -> Self {
        self.with_protocol_version(ProtocolVersion::V_2025_11_25)
    }
}

impl Handler for UpstreamClient {
    fn for_legacy(mut self) -> Self {
        let capabilities = ClientCapabilities::builder()
            .enable_elicitation_with(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new())
                    .with_url(UrlElicitationCapability::new()),
            )
            .build();
        self.info = ClientConfig::new(capabilities, self.info.client_info)
            .with_protocol_version(ProtocolVersion::V_2025_11_25);
        self
    }
}

pub(crate) async fn connect<S: Handler>(
    config: &Upstream,
    vault: &crate::vault::Vault,
    name: &str,
    handler: S,
) -> Result<RunningService<RoleClient, S>> {
    match config {
        Upstream::Stdio { command, args } => {
            let mut variables = BTreeMap::new();
            if let Some(bytes) = vault.read(name, &config.binding(name)?).await? {
                let stored: BTreeMap<String, String> = serde_json::from_slice(&bytes)?;
                for (key, value) in stored {
                    crate::credentials::valid_env_name(&key)?;
                    variables.insert(key, value);
                }
            }
            serve(handler, || spawn_stdio(command, args, &variables)).await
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
                    .with_context(|| {
                        format!(
                            "missing bearer credential for {name}; run mcp-relay auth set {name}"
                        )
                    })?;
                let token = std::str::from_utf8(&bytes)?.trim();
                if token.is_empty() || token.chars().any(char::is_control) {
                    bail!("invalid bearer credential");
                }
                transport.auth_header = Some(token.to_owned());
            }
            if *auth == Auth::Oauth {
                let mut authorization = AuthorizationManager::new(url).await?;
                authorization.set_credential_store(Credentials::new(vault.clone(), name, url));
                if !authorization.initialize_from_store().await? {
                    bail!("missing OAuth credential for {name}; run mcp-relay auth login {name}");
                }
                let client = AuthClient::new(http, authorization);
                return serve(handler, || {
                    Ok(StreamableHttpClientTransport::with_client(
                        client.clone(),
                        transport.clone(),
                    ))
                })
                .await;
            }
            serve(handler, || {
                Ok(StreamableHttpClientTransport::with_client(
                    http.clone(),
                    transport.clone(),
                ))
            })
            .await
        }
    }
}

fn fallback_to_legacy(error: &ClientInitializeError) -> bool {
    if error.is_authorization_required() {
        return false;
    }
    match error {
        ClientInitializeError::NoCompatibleProtocolVersion {
            server_supported, ..
        } => server_supported.iter().any(ProtocolVersion::has_initialize),
        ClientInitializeError::JsonRpcError(error) => {
            error.code != ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY
                && error.code != ErrorCode::HEADER_MISMATCH
        }
        ClientInitializeError::ConnectionClosed(_)
        | ClientInitializeError::LegacyFallbackFailed { .. } => true,
        _ => false,
    }
}

async fn serve<S, T, E, A>(
    handler: S,
    mut transport: impl FnMut() -> Result<T>,
) -> Result<RunningService<RoleClient, S>>
where
    S: Handler,
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(
        DISCOVER_TIMEOUT,
        handler
            .clone()
            .serve_with_lifecycle(transport()?, lifecycle()),
    )
    .await
    {
        Ok(Ok(running)) => Ok(running),
        Ok(Err(error)) if !fallback_to_legacy(&error) => Err(error.into()),
        Err(_) | Ok(Err(_)) => Ok(handler
            .for_legacy()
            .serve_with_lifecycle(transport()?, ClientLifecycleMode::Initialize)
            .await?),
    }
}

fn spawn_stdio(
    command: &str,
    args: &[String],
    variables: &BTreeMap<String, String>,
) -> Result<TokioChildProcess> {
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
    for (key, value) in variables {
        process.env(key, value);
    }
    let (transport, _) = TokioChildProcess::builder(process)
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(transport)
}

#[cfg(windows)]
fn resolve(
    command: &str,
    path: Option<&std::ffi::OsStr>,
    pathext: Option<&std::ffi::OsStr>,
) -> std::path::PathBuf {
    let pathext: Vec<String> = pathext
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .filter(|ext| !ext.is_empty())
        .map(str::to_owned)
        .collect();
    let exts: Vec<String> = match std::path::Path::new(command)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some(ext)
            if pathext
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(&format!(".{ext}"))) =>
        {
            vec![String::new()]
        }
        Some(_) => std::iter::once(String::new()).chain(pathext).collect(),
        None => pathext,
    };
    let dirs: Vec<std::path::PathBuf> = if command.contains(['\\', '/']) {
        vec![std::path::PathBuf::new()]
    } else {
        path.map(|path| {
            std::env::split_paths(path)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect()
        })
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

pub(crate) fn client_config() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("mcp-relay", env!("CARGO_PKG_VERSION")),
    )
    .with_protocol_version(ProtocolVersion::V_2026_07_28)
}

pub(crate) fn lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

#[cfg(test)]
#[path = "upstream_tests.rs"]
mod tests;
