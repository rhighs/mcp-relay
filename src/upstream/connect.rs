#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    ClientCapabilities, ClientConfig, ElicitationCapability, ErrorCode, FormElicitationCapability,
    Implementation, ProtocolVersion, UrlElicitationCapability,
};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService};
use rmcp::transport::auth::{AuthClient, AuthorizationManager, CredentialStore, OAuthClientConfig};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport};
use rmcp::{ClientLifecycleMode, ClientServiceExt};

use super::inbox::UpstreamClient;
use super::oauth::{
    BindingVerdict, OAuthClientKind, RegistrationCheck, check_oauth_issuer,
    check_oauth_token_endpoint, verify_oauth_metadata,
};
use super::stdio::spawn_stdio;
use crate::config::{Auth, Upstream};
use crate::storage::{LoadedOAuth, OAuthStore};
use crate::vault::Vault;

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

const DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn load_http_headers(
    config_headers: &BTreeMap<String, String>,
    vault: &Vault,
    name: &str,
    binding: &str,
) -> Result<HashMap<HeaderName, HeaderValue>> {
    let secret_headers = vault.read_headers(name, binding).await?.unwrap_or_default();
    crate::config::merge_headers(config_headers, &secret_headers)
}

pub(crate) async fn probe_oauth_challenge(
    http: &reqwest::Client,
    url: &str,
    headers: &HashMap<HeaderName, HeaderValue>,
) -> Option<String> {
    let mut request = http
        .post(url)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(name, value);
    }

    let response = tokio::time::timeout(PROBE_TIMEOUT, request.body("{}").send())
        .await
        .ok()?
        .ok()?;

    if response.status() != reqwest::StatusCode::UNAUTHORIZED {
        return None;
    }

    response
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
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

pub(crate) async fn connect<S: Handler>(
    config: &Upstream,
    vault: &Vault,
    name: &str,
    handler: S,
) -> Result<RunningService<RoleClient, S>> {
    match config {
        Upstream::Stdio { command, args, .. } => {
            let mut variables = BTreeMap::new();
            if let Some(bytes) = vault.read_json(name, &config.binding(name)?).await? {
                let stored: BTreeMap<String, String> = serde_json::from_slice(&bytes)?;
                for (key, value) in stored {
                    crate::credentials::valid_env_name(&key)?;
                    variables.insert(key, value);
                }
            }

            serve(handler, || spawn_stdio(command, args, &variables)).await
        }
        Upstream::Http {
            url, auth, headers, ..
        } => {
            let binding = config.binding(name)?;
            let custom_headers = load_http_headers(headers, vault, name, &binding).await?;
            let http = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?;
            let mut transport = StreamableHttpClientTransportConfig::with_uri(url.clone());
            if !custom_headers.is_empty() {
                transport = transport.custom_headers(custom_headers.clone());
            }

            if *auth == Auth::Bearer {
                let bytes = vault.read_string(name, &binding).await?.with_context(|| {
                    format!("missing bearer credential for {name}; run mcp-relay auth set {name}")
                })?;
                let token = std::str::from_utf8(&bytes)?.trim();
                if token.is_empty()
                    || token
                        .chars()
                        .any(|ch| ch.is_control() || ch.is_whitespace())
                {
                    bail!("invalid bearer credential");
                }
                transport.auth_header = Some(token.to_owned());
            }

            if *auth == Auth::Oauth {
                let mut store = OAuthStore::new(vault.clone(), name, binding);
                let Some(LoadedOAuth {
                    credentials,
                    client_secret,
                    token_endpoint: stored_token_endpoint,
                }) = store.load_stored().await?
                else {
                    bail!("missing OAuth credential for {name}; run mcp-relay auth login {name}");
                };
                let client_id = credentials.client_id;
                let stored_issuer = credentials.issuer;
                let client_kind = if client_secret.is_some() {
                    OAuthClientKind::Confidential
                } else {
                    OAuthClientKind::Public
                };

                let mut authorization = AuthorizationManager::new(url).await?;
                let challenge = probe_oauth_challenge(&http, url, &custom_headers).await;
                let resolution = authorization
                    .resolve_metadata_from_challenge(challenge.as_deref())
                    .await?;
                let source = resolution.source;
                let metadata = verify_oauth_metadata(
                    url,
                    resolution.metadata,
                    source,
                    RegistrationCheck::Skip,
                )
                .await?;
                if check_oauth_issuer(
                    stored_issuer.as_deref(),
                    metadata.issuer.as_deref(),
                    source,
                    client_kind,
                ) == BindingVerdict::RejectAndClear
                {
                    store.clear().await?;
                    bail!(
                        "OAuth authorization server issuer changed for {name}; run mcp-relay auth login {name}"
                    );
                }
                if check_oauth_token_endpoint(
                    stored_token_endpoint.as_deref(),
                    &metadata.token_endpoint,
                    client_kind,
                ) == BindingVerdict::RejectAndClear
                {
                    store.clear().await?;
                    bail!(
                        "OAuth token endpoint changed for {name}; run mcp-relay auth login {name}"
                    );
                }

                if let Some(secret) = client_secret.clone() {
                    store = store.with_client_secret(secret);
                }
                store = store.with_token_endpoint(metadata.token_endpoint.clone());
                authorization.set_credential_store(store);
                authorization.set_metadata(metadata);
                if !authorization.initialize_from_store().await? {
                    bail!("missing OAuth credential for {name}; run mcp-relay auth login {name}");
                }
                if let Some(secret) = client_secret {
                    authorization.configure_client(
                        OAuthClientConfig::new(client_id, url).with_client_secret(secret.as_str()),
                    )?;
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
        ClientInitializeError::ConnectionClosed(_) => true,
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
