use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub listen: SocketAddr,
    pub concurrency: usize,
    pub timeout_seconds: u64,
    #[serde(default)]
    pub upstreams: BTreeMap<String, Upstream>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7811".parse().expect("literal socket address"),
            concurrency: 32,
            timeout_seconds: 60,
            upstreams: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Upstream {
    Http {
        url: String,
        #[serde(default)]
        auth: Auth,
    },
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
    },
}

pub(crate) fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 32
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("upstream name must contain 1-32 lowercase letters, digits, or hyphens");
    }
    Ok(())
}

impl Config {
    pub(crate) fn validate(&self) -> Result<()> {
        if !(1..=256).contains(&self.concurrency) || !(1..=3600).contains(&self.timeout_seconds) {
            bail!("concurrency must be 1-256 and timeout_seconds must be 1-3600");
        }
        if !self.listen.ip().is_loopback() && !self.listen.ip().is_unspecified() {
            bail!("listen must be a loopback or unspecified address");
        }
        if self.upstreams.len() > 64 {
            bail!("at most 64 upstreams are supported");
        }
        for (name, upstream) in &self.upstreams {
            valid_name(name)?;
            if name == "relay-access" {
                bail!("relay-access is reserved for the local gateway");
            }
            match upstream {
                Upstream::Http { url, .. } => {
                    let url = url::Url::parse(url).context("invalid upstream URL")?;
                    if !url.username().is_empty()
                        || url.password().is_some()
                        || url.fragment().is_some()
                        || url.query().is_some()
                    {
                        bail!(
                            "upstream URLs cannot contain credentials, queries, or fragments; use --auth bearer with mcp-relay auth set, or --auth oauth with mcp-relay auth login"
                        );
                    }
                    let local = url.host_str().is_some_and(|host| {
                        host == "localhost" || host == "127.0.0.1" || host == "[::1]"
                    });
                    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
                        bail!("upstreams require HTTPS, except loopback HTTP");
                    }
                }
                Upstream::Stdio { command, .. } if command.is_empty() => {
                    bail!("command cannot be empty")
                }
                Upstream::Stdio { .. } => {}
            }
        }
        Ok(())
    }

    pub(crate) async fn load(home: &Path) -> Result<Self> {
        let text = tokio::fs::read_to_string(home.join("config.toml"))
            .await
            .context("read config; run mcp-relay init first")?;
        let config: Self = toml::from_str(&text).context("parse config.toml")?;
        config.validate()?;
        Ok(config)
    }

    pub(crate) async fn save(&self, home: &Path) -> Result<()> {
        self.validate()?;
        crate::storage::write_private(
            &home.join("config.toml"),
            toml::to_string_pretty(self)?.as_bytes(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_boundaries() {
        for name in ["", "UPPER", "a__b", "../escape", "with space"] {
            assert!(valid_name(name).is_err(), "accepted {name:?}");
        }
        assert!(valid_name("vercel-2").is_ok());
        let config = Config {
            concurrency: 0,
            ..Config::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn listen_accepts_only_loopback_or_unspecified_addresses() {
        for listen in ["127.0.0.1:7811", "[::1]:7811", "0.0.0.0:7811", "[::]:7811"] {
            let config = Config {
                listen: listen.parse().unwrap(),
                ..Config::default()
            };
            assert!(config.validate().is_ok(), "rejected {listen}");
        }
        for listen in ["192.168.1.5:7811", "[2001:db8::1]:7811"] {
            let config = Config {
                listen: listen.parse().unwrap(),
                ..Config::default()
            };
            assert!(config.validate().is_err(), "accepted {listen}");
        }
    }

    #[test]
    fn configuration_round_trip_and_url_policy() {
        let mut config = Config::default();
        for url in ["https://mcp.vercel.com", "http://127.0.0.1:3000/mcp"] {
            config.upstreams.insert(
                "test".into(),
                Upstream::Http {
                    url: url.into(),
                    auth: Auth::None,
                },
            );
            assert!(config.validate().is_ok());
            let restored: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(restored.upstreams, config.upstreams);
        }
        for url in [
            "http://example.com/mcp",
            "https://user:pass@example.com",
            "file:///tmp/mcp",
            "https://example.com?key=secret",
        ] {
            config.upstreams.insert(
                "test".into(),
                Upstream::Http {
                    url: url.into(),
                    auth: Auth::None,
                },
            );
            assert!(config.validate().is_err(), "accepted {url}");
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Auth {
    #[default]
    None,
    Bearer,
    Oauth,
}

impl Upstream {
    pub(crate) fn binding(&self, name: &str) -> Result<String> {
        Ok(format!("{name}|{}", serde_json::to_string(self)?))
    }
}
