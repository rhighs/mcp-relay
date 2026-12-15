use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    ClientCapabilities, ClientConfig, ElicitationCapability, ErrorCode, FormElicitationCapability,
    Implementation, ProtocolVersion, UrlElicitationCapability,
};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService};
use rmcp::transport::auth::{AuthClient, AuthorizationManager, OAuthClientConfig};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport};
use rmcp::{ClientLifecycleMode, ClientServiceExt};

use super::inbox::UpstreamClient;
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
                }) = store.load_stored().await?
                else {
                    bail!("missing OAuth credential for {name}; run mcp-relay auth login {name}");
                };
                let client_id = credentials.client_id;
                if let Some(secret) = client_secret.clone() {
                    store = store.with_client_secret(secret);
                }

                let mut authorization = AuthorizationManager::new(url).await?;
                authorization.set_credential_store(store);
                let challenge = probe_oauth_challenge(&http, url, &custom_headers).await;
                let resolution = authorization
                    .resolve_metadata_from_challenge(challenge.as_deref())
                    .await?;
                authorization.set_metadata(resolution.metadata);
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

#[cfg(test)]
mod tests {
    use super::super::inbox::Inbox;
    use super::super::progress::Progress;
    use super::*;

    #[test]
    fn modern_client_config_declares_no_capabilities_while_legacy_attaches_elicitation() {
        let modern = client_config();
        assert_eq!(modern.capabilities, ClientCapabilities::default());

        let legacy = UpstreamClient {
            info: modern,
            progress: Progress::default(),
            inbox: Inbox::default(),
        }
        .for_legacy();

        let elicitation = legacy.info.capabilities.elicitation.unwrap();
        assert!(elicitation.form.is_some());
        assert!(elicitation.url.is_some());
        assert_eq!(legacy.info.protocol_version, ProtocolVersion::V_2025_11_25);
    }

    #[test]
    fn fallback_handles_legacy_errors_and_rejects_modern_ones() {
        assert!(fallback_to_legacy(
            &ClientInitializeError::ConnectionClosed("discover response".into())
        ));
        assert!(fallback_to_legacy(&ClientInitializeError::JsonRpcError(
            rmcp::ErrorData::method_not_found::<rmcp::model::PingRequestMethod>()
        )));

        assert!(!fallback_to_legacy(&ClientInitializeError::JsonRpcError(
            rmcp::ErrorData::new(ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY, "cap", None)
        )));
        assert!(!fallback_to_legacy(&ClientInitializeError::JsonRpcError(
            rmcp::ErrorData::new(ErrorCode::HEADER_MISMATCH, "header", None)
        )));
    }

    #[tokio::test]
    async fn load_http_headers_merges_overrides_marks_sensitive_and_revalidates() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(dir.path(), crate::config::Credentials::File, None)
            .await
            .unwrap();
        let binding = "api|binding";
        let config_headers = BTreeMap::from([
            ("X-Tenant".to_owned(), "acme".to_owned()),
            ("X-Shared".to_owned(), "from-config".to_owned()),
        ]);
        let secret_headers = BTreeMap::from([
            ("x-shared".to_owned(), "from-secret".to_owned()),
            ("X-Api-Key".to_owned(), "secret-val".to_owned()),
        ]);
        vault
            .write_headers("api", binding, &secret_headers)
            .await
            .unwrap();

        let merged = load_http_headers(&config_headers, &vault, "api", binding)
            .await
            .unwrap();
        assert_eq!(merged[&HeaderName::from_static("x-tenant")], "acme");
        assert!(!merged[&HeaderName::from_static("x-tenant")].is_sensitive());
        assert_eq!(merged[&HeaderName::from_static("x-shared")], "from-secret");
        assert!(merged[&HeaderName::from_static("x-shared")].is_sensitive());
        assert_eq!(merged[&HeaderName::from_static("x-api-key")], "secret-val");
        assert!(merged[&HeaderName::from_static("x-api-key")].is_sensitive());

        vault
            .write_headers(
                "api",
                binding,
                &BTreeMap::from([("Authorization".to_owned(), "Bearer tampered".to_owned())]),
            )
            .await
            .unwrap();
        assert!(
            load_http_headers(&config_headers, &vault, "api", binding)
                .await
                .is_err()
        );
    }
}
