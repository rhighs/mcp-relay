mod host;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use rmcp::transport::auth::{AuthorizationMetadata, AuthorizationMetadataSource};

use self::host::{IssuerAddressResolver, is_same_origin, validate_issuer_host};
use crate::config::validate_oauth_endpoint;

const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_METADATA_BODY_BYTES: usize = 1024 * 1024;

const MAX_DISCOVERY_REDIRECTS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OAuthClientKind {
    Public,
    Confidential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BindingVerdict {
    Allow,
    RejectAndClear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistrationCheck {
    Skip,
    RequireValid,
}

pub(crate) async fn verify_oauth_metadata(
    upstream_url: &str,
    metadata: AuthorizationMetadata,
    source: AuthorizationMetadataSource,
    registration: RegistrationCheck,
) -> Result<AuthorizationMetadata> {
    validate_metadata_endpoints(upstream_url, &metadata, registration)?;

    if source == AuthorizationMetadataSource::LegacyEndpointFallback {
        return Ok(metadata);
    }

    let Some(raw_issuer) = metadata.issuer.as_deref() else {
        bail!("OAuth authorization server metadata is missing issuer");
    };
    if raw_issuer.trim().is_empty() || raw_issuer.trim() != raw_issuer {
        bail!("OAuth authorization server metadata has invalid issuer");
    }

    let issuer_url = validate_oauth_endpoint(upstream_url, raw_issuer, "OAuth issuer")?;
    if issuer_url.query().is_some() {
        bail!("OAuth issuer cannot contain a query string");
    }
    let upstream = url::Url::parse(upstream_url).context("invalid upstream URL")?;
    validate_issuer_host(&upstream, &issuer_url)?;

    if source == AuthorizationMetadataSource::AuthorizationServerMetadata {
        return Ok(metadata);
    }

    let authoritative = fetch_authoritative_metadata(&upstream, &issuer_url, raw_issuer).await?;
    validate_metadata_endpoints(upstream_url, &authoritative, registration)?;

    if metadata.authorization_endpoint != authoritative.authorization_endpoint {
        bail!("OAuth authorization endpoint does not match authoritative issuer metadata");
    }
    if metadata.token_endpoint != authoritative.token_endpoint {
        bail!("OAuth token endpoint does not match authoritative issuer metadata");
    }
    if registration == RegistrationCheck::RequireValid
        && metadata.registration_endpoint != authoritative.registration_endpoint
    {
        bail!("OAuth registration endpoint does not match authoritative issuer metadata");
    }

    Ok(authoritative)
}

pub(crate) fn check_oauth_issuer(
    stored_issuer: Option<&str>,
    resolved_issuer: Option<&str>,
    source: AuthorizationMetadataSource,
    client_kind: OAuthClientKind,
) -> BindingVerdict {
    let stored = stored_issuer
        .filter(|value| !value.trim().is_empty())
        .map(normalize_issuer);
    let resolved = match source {
        AuthorizationMetadataSource::LegacyEndpointFallback => None,
        _ => resolved_issuer
            .filter(|value| !value.trim().is_empty())
            .map(normalize_issuer),
    };

    match (client_kind, source, stored, resolved) {
        (_, _, Some(_), None) => BindingVerdict::RejectAndClear,
        (
            OAuthClientKind::Confidential,
            AuthorizationMetadataSource::LegacyEndpointFallback,
            None,
            None,
        ) => BindingVerdict::Allow,
        (OAuthClientKind::Confidential, _, None, None | Some(_)) => BindingVerdict::RejectAndClear,
        (OAuthClientKind::Confidential, _, Some(stored), Some(resolved)) if stored != resolved => {
            BindingVerdict::RejectAndClear
        }
        (OAuthClientKind::Public, source, None, None)
            if source != AuthorizationMetadataSource::LegacyEndpointFallback =>
        {
            BindingVerdict::RejectAndClear
        }
        _ => BindingVerdict::Allow,
    }
}

pub(crate) fn check_oauth_token_endpoint(
    stored_token_endpoint: Option<&str>,
    resolved_token_endpoint: &str,
    client_kind: OAuthClientKind,
) -> BindingVerdict {
    let stored = stored_token_endpoint.filter(|value| !value.trim().is_empty());
    match (client_kind, stored) {
        (OAuthClientKind::Confidential, None) => BindingVerdict::RejectAndClear,
        (_, Some(pinned)) if pinned != resolved_token_endpoint => BindingVerdict::RejectAndClear,
        _ => BindingVerdict::Allow,
    }
}

fn validate_metadata_endpoints(
    upstream_url: &str,
    metadata: &AuthorizationMetadata,
    registration: RegistrationCheck,
) -> Result<()> {
    validate_oauth_endpoint(
        upstream_url,
        &metadata.authorization_endpoint,
        "OAuth authorization endpoint",
    )?;
    validate_oauth_endpoint(
        upstream_url,
        &metadata.token_endpoint,
        "OAuth token endpoint",
    )?;
    if registration == RegistrationCheck::RequireValid
        && let Some(registration_endpoint) = metadata.registration_endpoint.as_deref()
    {
        validate_oauth_endpoint(
            upstream_url,
            registration_endpoint,
            "OAuth registration endpoint",
        )?;
    }
    Ok(())
}

fn normalize_issuer(issuer: &str) -> &str {
    issuer
        .strip_suffix('/')
        .filter(|without_slash| {
            url::Url::parse(without_slash)
                .map(|url| url.path().is_empty() || url.path() == "/")
                .unwrap_or(false)
        })
        .unwrap_or(issuer)
}

fn discovery_urls_for_issuer(issuer: &url::Url) -> Vec<url::Url> {
    let trimmed = issuer.path().trim_start_matches('/').trim_end_matches('/');
    let build = |path: String| {
        let mut candidate = issuer.clone();
        candidate.set_query(None);
        candidate.set_fragment(None);
        candidate.set_path(&path);
        candidate
    };

    if trimmed.is_empty() {
        vec![
            build("/.well-known/oauth-authorization-server".to_owned()),
            build("/.well-known/openid-configuration".to_owned()),
        ]
    } else {
        vec![
            build(format!("/.well-known/oauth-authorization-server/{trimmed}")),
            build(format!("/.well-known/openid-configuration/{trimmed}")),
            build(format!("/{trimmed}/.well-known/openid-configuration")),
        ]
    }
}

async fn fetch_authoritative_metadata(
    upstream: &url::Url,
    issuer_url: &url::Url,
    expected_issuer: &str,
) -> Result<AuthorizationMetadata> {
    let client = reqwest::Client::builder()
        .timeout(VERIFY_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(Arc::new(IssuerAddressResolver::for_upstream(upstream)))
        .build()?;

    for candidate in discovery_urls_for_issuer(issuer_url) {
        let Some(body) = fetch_discovery_body(&client, &candidate).await? else {
            continue;
        };
        let Ok(metadata) = serde_json::from_slice::<AuthorizationMetadata>(&body) else {
            continue;
        };
        let Some(received_issuer) = metadata.issuer.as_deref() else {
            bail!("authoritative OAuth metadata from issuer is missing issuer field");
        };
        if received_issuer.trim() != received_issuer
            || normalize_issuer(received_issuer) != normalize_issuer(expected_issuer)
        {
            bail!("authoritative OAuth metadata issuer mismatch");
        }
        return Ok(metadata);
    }

    bail!("failed to verify OAuth authorization server metadata from issuer")
}

async fn fetch_discovery_body(client: &reqwest::Client, url: &url::Url) -> Result<Option<Vec<u8>>> {
    let mut current = url.clone();
    for _ in 0..MAX_DISCOVERY_REDIRECTS {
        let mut response = client
            .get(current.as_str())
            .header("MCP-Protocol-Version", "2024-11-05")
            .send()
            .await
            .context("fetch authoritative OAuth issuer metadata")?;

        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                return Ok(None);
            };
            let location = location
                .to_str()
                .context("invalid redirect location in OAuth metadata discovery")?;
            let next = current
                .join(location)
                .context("invalid redirect URL in OAuth metadata discovery")?;
            if !is_same_origin(&current, &next)
                || !next.username().is_empty()
                || next.password().is_some()
            {
                bail!("OAuth issuer metadata discovery redirected across origins");
            }
            current = next;
            continue;
        }

        if status.is_server_error()
            || matches!(
                status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_EARLY | StatusCode::TOO_MANY_REQUESTS
            )
        {
            bail!("authoritative OAuth issuer metadata returned HTTP {status}");
        }
        if status != StatusCode::OK {
            return Ok(None);
        }

        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .context("read authoritative OAuth issuer metadata")?
        {
            if chunk.len() > MAX_METADATA_BODY_BYTES.saturating_sub(body.len()) {
                bail!("authoritative OAuth issuer metadata response exceeds size limit");
            }
            body.extend_from_slice(&chunk);
        }
        return Ok(Some(body));
    }

    bail!("OAuth issuer metadata discovery exceeded redirect limit")
}
