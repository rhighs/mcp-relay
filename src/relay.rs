use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rmcp::service::ClientInitializeError;
use zeroize::Zeroizing;

use crate::config::{Auth, Config, Upstream};
use crate::vault::Vault;

pub(crate) const ACCESS_NAME: &str = "relay-access";

pub(crate) const ACCESS_BINDING: &str = "local-access";

const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn read_access_token(vault: &Vault) -> Result<Option<Zeroizing<Vec<u8>>>> {
    vault.read_string(ACCESS_NAME, ACCESS_BINDING).await
}

pub(crate) async fn access_token(vault: &Vault) -> Result<Zeroizing<Vec<u8>>> {
    read_access_token(vault)
        .await?
        .context("relay access token missing; run mcp-relay init")
}

fn base_url(config: &Config) -> String {
    let address = match config.listen.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => format!("127.0.0.1:{}", config.listen.port()),
        IpAddr::V6(ip) if ip.is_unspecified() => format!("[::1]:{}", config.listen.port()),
        _ => config.listen.to_string(),
    };

    format!("http://{address}")
}

pub(crate) fn endpoint(config: &Config) -> String {
    format!("{}/mcp", base_url(config))
}

pub(crate) async fn health(config: &Config, vault: &Vault) -> Result<()> {
    let token = access_token(vault).await?;

    reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(format!("{}/health", base_url(config)))
        .bearer_auth(std::str::from_utf8(&token)?)
        .timeout(HEALTH_TIMEOUT)
        .send()
        .await
        .context("relay unavailable; run mcp-relay serve or mcp-relay service install")?
        .error_for_status()?;

    Ok(())
}

pub(crate) async fn doctor(config: &Config, vault: &Vault) -> Result<()> {
    let mut checks = tokio::task::JoinSet::new();
    let mut disabled = Vec::new();

    for (name, upstream) in &config.upstreams {
        if !upstream.is_enabled() {
            disabled.push(name.clone());
            continue;
        }
        let name = name.clone();
        let upstream = upstream.clone();
        let vault = vault.clone();

        checks.spawn(async move {
            let outcome = tokio::time::timeout(
                crate::upstream::CONNECT_TIMEOUT,
                crate::upstream::connect(
                    &upstream,
                    &vault,
                    &name,
                    crate::upstream::client_config(),
                ),
            )
            .await;

            let diagnosis = match outcome {
                Ok(Ok(client)) => {
                    let _ = client.cancel().await;
                    Ok(())
                }
                Ok(Err(error)) => Err(diagnose(&name, &upstream, &error)),
                Err(_) => Err("timed out connecting to upstream".to_owned()),
            };

            (name, diagnosis)
        });
    }

    let mut results = BTreeMap::new();
    while let Some(joined) = checks.join_next().await {
        let (name, diagnosis) = joined?;
        results.insert(name, diagnosis);
    }

    for name in disabled {
        println!("{name:20} disabled (skipped)");
    }

    let mut failed = false;
    for (name, diagnosis) in results {
        match diagnosis {
            Ok(()) => println!("{name:20} connected"),
            Err(reason) => {
                eprintln!("{name:20} {reason}");
                failed = true;
            }
        }
    }

    if failed {
        bail!("one or more upstreams are unavailable");
    }

    Ok(())
}

fn diagnose(name: &str, upstream: &Upstream, error: &anyhow::Error) -> String {
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<tokio::time::error::Elapsed>()
            .is_some()
    }) {
        return "timed out connecting to upstream".to_owned();
    }

    let text = error.to_string();
    if text.contains("missing OAuth credential") {
        return format!("not logged in (run mcp-relay auth login {name})");
    }
    if text.contains("missing bearer credential") {
        return format!("missing bearer token (run mcp-relay auth set {name})");
    }
    if text.contains("expected string credential") || text.contains("expected JSON object") {
        return format!("credential type mismatch (re-authenticate {name})");
    }

    let auth_required = error.chain().any(|cause| {
        cause
            .downcast_ref::<ClientInitializeError>()
            .is_some_and(ClientInitializeError::is_authorization_required)
    });
    if auth_required {
        return match upstream {
            Upstream::Http {
                auth: Auth::Oauth, ..
            } => format!("authorization required (run mcp-relay auth login {name})"),
            Upstream::Http {
                auth: Auth::Bearer, ..
            } => format!("authorization rejected (check token with mcp-relay auth set {name})"),
            _ => "authorization required by upstream".to_owned(),
        };
    }

    match upstream {
        Upstream::Stdio { .. } => "unavailable (check executable, arguments, and PATH)".to_owned(),
        Upstream::Http { .. } => "unavailable (check login, URL, and network)".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_maps_ipv4_and_ipv6_unspecified_addresses_to_loopback() {
        let v4 = Config {
            listen: "0.0.0.0:7811".parse().unwrap(),
            ..Config::default()
        };
        assert_eq!(endpoint(&v4), "http://127.0.0.1:7811/mcp");

        let v6 = Config {
            listen: "[::]:7811".parse().unwrap(),
            ..Config::default()
        };
        assert_eq!(endpoint(&v6), "http://[::1]:7811/mcp");
    }

    #[test]
    fn diagnose_gives_actionable_hints_without_leaking_raw_errors() {
        let oauth = Upstream::Http {
            url: "https://example.com/mcp".into(),
            auth: Auth::Oauth,
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: crate::config::UpstreamDisclosure::Inherit,
        };
        let bearer = Upstream::Http {
            url: "https://example.com/mcp".into(),
            auth: Auth::Bearer,
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: crate::config::UpstreamDisclosure::Inherit,
        };
        let stdio = Upstream::Stdio {
            command: "missing".into(),
            args: Vec::new(),
            enabled: true,
            disclosure: crate::config::UpstreamDisclosure::Inherit,
        };

        assert!(
            diagnose(
                "vercel",
                &oauth,
                &anyhow::anyhow!("missing OAuth credential for vercel")
            )
            .contains("mcp-relay auth login vercel")
        );
        assert!(
            diagnose(
                "endurance",
                &bearer,
                &anyhow::anyhow!("missing bearer credential for endurance")
            )
            .contains("mcp-relay auth set endurance")
        );
        assert!(
            diagnose("local", &stdio, &anyhow::anyhow!("secret-token-xyz"))
                .contains("check executable")
        );
        assert!(
            !diagnose("local", &stdio, &anyhow::anyhow!("secret-token-xyz"))
                .contains("secret-token-xyz")
        );
    }
}
