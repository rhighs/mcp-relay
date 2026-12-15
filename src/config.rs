use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const DEFAULT_LISTEN: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7811));

const DEFAULT_CONCURRENCY: usize = 32;

const MAX_CONCURRENCY: usize = 256;

const DEFAULT_TIMEOUT_SECONDS: u64 = 60;

const MAX_TIMEOUT_SECONDS: u64 = 3600;

const MAX_NAME_LEN: usize = 32;

const MAX_UPSTREAMS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) listen: SocketAddr,
    pub(crate) concurrency: usize,
    pub(crate) timeout_seconds: u64,
    #[serde(default)]
    pub(crate) credentials: Credentials,
    #[serde(default)]
    pub(crate) upstreams: BTreeMap<String, Upstream>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN,
            concurrency: DEFAULT_CONCURRENCY,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            credentials: Credentials::File,
            upstreams: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Credentials {
    #[default]
    Vault,
    File,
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

pub(crate) fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_NAME_LEN
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("upstream name must contain 1-32 lowercase letters, digits, or hyphens");
    }

    Ok(())
}

pub(crate) fn is_https_or_loopback(url: &url::Url) -> bool {
    let local = url
        .host_str()
        .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]");

    url.scheme() == "https" || (url.scheme() == "http" && local)
}

impl Config {
    fn validate(&self) -> Result<()> {
        if !(1..=MAX_CONCURRENCY).contains(&self.concurrency)
            || !(1..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds)
        {
            bail!("concurrency must be 1-256 and timeout_seconds must be 1-3600");
        }

        if !self.listen.ip().is_loopback() && !self.listen.ip().is_unspecified() {
            bail!("listen must be a loopback or unspecified address");
        }

        if self.upstreams.len() > MAX_UPSTREAMS {
            bail!("at most 64 upstreams are supported");
        }

        for (name, upstream) in &self.upstreams {
            valid_name(name)?;
            if name == crate::relay::ACCESS_NAME {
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
                    if !is_https_or_loopback(&url) {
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

    #[test]
    fn credentials_storage_defaults_to_file_for_new_configs_and_vault_for_legacy_toml() {
        let legacy: Config =
            toml::from_str("listen = \"127.0.0.1:7811\"\nconcurrency = 32\ntimeout_seconds = 60\n")
                .unwrap();
        assert_eq!(legacy.credentials, Credentials::Vault);

        let default_toml = toml::to_string(&Config::default()).unwrap();
        assert!(default_toml.contains("credentials = \"file\""));
        let restored: Config = toml::from_str(&default_toml).unwrap();
        assert_eq!(restored.credentials, Credentials::File);

        let vault_config = Config {
            credentials: Credentials::Vault,
            ..Config::default()
        };
        let vault_toml = toml::to_string(&vault_config).unwrap();
        assert!(vault_toml.contains("credentials = \"vault\""));
        let restored: Config = toml::from_str(&vault_toml).unwrap();
        assert_eq!(restored.credentials, Credentials::Vault);
    }
}
