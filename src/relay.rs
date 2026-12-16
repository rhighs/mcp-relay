use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rmcp::service::ClientInitializeError;
use zeroize::Zeroizing;

use crate::config::{Auth, Config, Upstream};
use crate::gateway::{Filter, Selection, glob_matches};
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

pub(crate) fn endpoint(config: &Config, selection: &Selection) -> String {
    match selection {
        Selection::Root => format!("{}/mcp", base_url(config)),
        Selection::Profiles(names) => format!("{}/mcp/{}", base_url(config), names.join("+")),
    }
}

pub(crate) fn select(config: &Config, profile: Option<&str>) -> Result<(Selection, Filter)> {
    let selection = Selection::parse(profile)?;
    let filter = selection.resolve(&config.profiles)?;
    Ok((selection, filter))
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

fn profile_globs(config: &Config) -> BTreeMap<String, Vec<(String, String)>> {
    let mut globs: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (profile, entries) in &config.profiles {
        for entry in entries {
            if let Some((server, glob)) = entry.split_once(':') {
                globs
                    .entry(server.to_owned())
                    .or_default()
                    .push((profile.clone(), glob.to_owned()));
            }
        }
    }
    globs
}

fn unmatched_globs(server: &str, globs: &[(String, String)], tools: &[String]) -> Vec<String> {
    globs
        .iter()
        .filter(|(_, glob)| !tools.iter().any(|tool| glob_matches(glob, tool)))
        .map(|(profile, glob)| format!("profile {profile} entry {server}:{glob} matches no tool"))
        .collect()
}

pub(crate) async fn doctor(config: &Config, vault: &Vault) -> Result<()> {
    let mut checks = tokio::task::JoinSet::new();
    let mut disabled = Vec::new();
    let mut globs = profile_globs(config);

    for (name, upstream) in &config.upstreams {
        if !upstream.is_enabled() {
            disabled.push(name.clone());
            continue;
        }
        let name = name.clone();
        let upstream = upstream.clone();
        let vault = vault.clone();
        let globs = globs.remove(&name).unwrap_or_default();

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
                    let warnings = if globs.is_empty() {
                        Vec::new()
                    } else {
                        let listed =
                            tokio::time::timeout(HEALTH_TIMEOUT, client.list_all_tools()).await;
                        match listed {
                            Ok(Ok(tools)) => {
                                let names: Vec<String> =
                                    tools.into_iter().map(|tool| tool.name.into()).collect();
                                unmatched_globs(&name, &globs, &names)
                            }
                            _ => vec!["could not list tools to check profile globs".to_owned()],
                        }
                    };
                    let _ = client.cancel().await;
                    Ok(warnings)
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
            Ok(warnings) => {
                println!("{name:20} connected");
                for warning in warnings {
                    eprintln!("warning: {name}: {warning}");
                }
            }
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
        assert_eq!(endpoint(&v4, &Selection::Root), "http://127.0.0.1:7811/mcp");

        let v6 = Config {
            listen: "[::]:7811".parse().unwrap(),
            ..Config::default()
        };
        assert_eq!(endpoint(&v6, &Selection::Root), "http://[::1]:7811/mcp");
    }

    #[test]
    fn endpoint_and_select_carry_profile_selections() {
        let cfg = Config {
            listen: "127.0.0.1:7811".parse().unwrap(),
            profiles: BTreeMap::from([
                ("sre".into(), Vec::new()),
                ("analytics".into(), Vec::new()),
            ]),
            ..Config::default()
        };
        let (sel, filter) = select(&cfg, None).unwrap();
        assert_eq!(endpoint(&cfg, &sel), "http://127.0.0.1:7811/mcp");
        assert_eq!(filter, Filter::All);
        let (sel, _) = select(&cfg, Some("sre")).unwrap();
        assert_eq!(endpoint(&cfg, &sel), "http://127.0.0.1:7811/mcp/sre");
        let (sel, _) = select(&cfg, Some("sre+analytics")).unwrap();
        assert_eq!(
            endpoint(&cfg, &sel),
            "http://127.0.0.1:7811/mcp/sre+analytics"
        );
        let err = select(&cfg, Some("ops")).unwrap_err().to_string();
        assert!(err.contains("analytics, sre"), "{err}");
    }

    #[test]
    fn profile_globs_report_entries_matching_no_tool() {
        let cfg = Config {
            profiles: BTreeMap::from([
                (
                    "sre".into(),
                    vec!["signoz".into(), "cloudflare:dns_*".into()],
                ),
                ("ops".into(), vec!["cloudflare:zone_*".into()]),
            ]),
            ..Config::default()
        };
        let globs = profile_globs(&cfg);
        assert_eq!(globs.keys().collect::<Vec<_>>(), ["cloudflare"]);
        let tools = vec!["dns_list".to_owned(), "workers_list".to_owned()];
        assert_eq!(
            unmatched_globs("cloudflare", &globs["cloudflare"], &tools),
            ["profile ops entry cloudflare:zone_* matches no tool"]
        );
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
