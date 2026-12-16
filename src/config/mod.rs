mod http;
mod profile;
mod progressive;
mod set;

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub(crate) use http::{
    merge_headers, validate_header_name, validate_header_value, validate_headers,
    validate_oauth_endpoint,
};
pub(crate) use profile::{
    parse_entry as parse_profile_entry, strip_server as strip_profile_server,
};
pub(crate) use progressive::{
    DESCRIBE_TOOL, Disclosure, LIST_SERVERS_TOOL, MAX_SEARCH_LIMIT, ProgressiveConfig,
    UpstreamDisclosure, default_true, is_true,
};
pub(crate) use set::apply as set_value;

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
    pub(crate) disclosure: Disclosure,
    #[serde(default, skip_serializing_if = "ProgressiveConfig::is_default")]
    pub(crate) progressive: ProgressiveConfig,
    #[serde(default)]
    pub(crate) upstreams: BTreeMap<String, Upstream>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) profiles: BTreeMap<String, Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: DEFAULT_LISTEN,
            concurrency: DEFAULT_CONCURRENCY,
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            credentials: Credentials::File,
            disclosure: Disclosure::Flat,
            progressive: ProgressiveConfig::default(),
            upstreams: BTreeMap::new(),
            profiles: BTreeMap::new(),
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
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        enabled: bool,
        #[serde(default, skip_serializing_if = "UpstreamDisclosure::is_inherit")]
        disclosure: UpstreamDisclosure,
    },
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        enabled: bool,
        #[serde(default, skip_serializing_if = "UpstreamDisclosure::is_inherit")]
        disclosure: UpstreamDisclosure,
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

#[derive(Serialize)]
#[serde(tag = "transport", rename_all = "kebab-case")]
enum BindingIdentity<'a> {
    Http {
        url: &'a str,
        auth: Auth,
    },
    Stdio {
        command: &'a str,
        args: &'a [String],
    },
}

impl Upstream {
    pub(crate) fn binding(&self, name: &str) -> Result<String> {
        let identity = match self {
            Upstream::Http { url, auth, .. } => BindingIdentity::Http { url, auth: *auth },
            Upstream::Stdio { command, args, .. } => BindingIdentity::Stdio { command, args },
        };
        Ok(format!("{name}|{}", serde_json::to_string(&identity)?))
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Upstream::Http { .. } => "http",
            Upstream::Stdio { .. } => "stdio",
        }
    }

    pub(crate) fn auth_label(&self) -> &'static str {
        match self {
            Upstream::Http { auth, .. } => match auth {
                Auth::None => "none",
                Auth::Bearer => "bearer",
                Auth::Oauth => "oauth",
            },
            Upstream::Stdio { .. } => "env",
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        match self {
            Upstream::Http { enabled, .. } | Upstream::Stdio { enabled, .. } => *enabled,
        }
    }

    pub(crate) fn disclosure(&self) -> UpstreamDisclosure {
        match self {
            Upstream::Http { disclosure, .. } | Upstream::Stdio { disclosure, .. } => *disclosure,
        }
    }

    pub(crate) fn effective_disclosure(&self, global: Disclosure) -> Disclosure {
        self.disclosure().resolve(global)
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

impl Config {
    pub(crate) fn validate(&self) -> Result<()> {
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
                Upstream::Http { url, headers, .. } => {
                    http::validate_url(url)?;
                    http::validate_headers(headers)?;
                }
                Upstream::Stdio { command, .. } if command.is_empty() => {
                    bail!("command cannot be empty")
                }
                Upstream::Stdio { .. } => {}
            }
        }

        self.progressive.validate(&self.upstreams)?;
        profile::validate(&self.profiles, &self.upstreams)?;

        Ok(())
    }

    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        let text = std::str::from_utf8(bytes).context("config.toml is not valid UTF-8")?;
        let config: Self = toml::from_str(text).context("parse config.toml")?;

        config.validate()?;

        Ok(config)
    }

    pub(crate) async fn load(home: &Path) -> Result<Self> {
        let bytes = tokio::fs::read(home.join("config.toml"))
            .await
            .context("read config; run mcp-relay init first")?;

        Self::parse(&bytes)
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
    fn configuration_round_trip_url_policy_and_stable_binding() {
        let mut config = Config::default();

        for url in [
            "https://mcp.vercel.com",
            "http://127.0.0.1:3000/mcp?toolsets=issues&readonly=true",
        ] {
            config.upstreams.insert(
                "test".into(),
                Upstream::Http {
                    url: url.into(),
                    auth: Auth::None,
                    headers: BTreeMap::from([("X-Tenant".into(), "acme".into())]),
                    enabled: true,
                    disclosure: UpstreamDisclosure::Inherit,
                },
            );
            assert!(config.validate().is_ok());
            let restored: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(restored.upstreams, config.upstreams);
        }

        let enabled_flat = Upstream::Http {
            url: "https://mcp.vercel.com".into(),
            auth: Auth::Oauth,
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Flat,
        };
        let disabled_prog = Upstream::Http {
            url: "https://mcp.vercel.com".into(),
            auth: Auth::Oauth,
            headers: BTreeMap::from([("X-Tenant".into(), "acme".into())]),
            enabled: false,
            disclosure: UpstreamDisclosure::Progressive,
        };
        let as_bearer = Upstream::Http {
            url: "https://mcp.vercel.com".into(),
            auth: Auth::Bearer,
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Flat,
        };
        assert_eq!(
            enabled_flat.binding("vercel").unwrap(),
            disabled_prog.binding("vercel").unwrap()
        );
        assert_ne!(
            enabled_flat.binding("vercel").unwrap(),
            as_bearer.binding("vercel").unwrap()
        );

        for url in [
            "http://example.com/mcp",
            "https://user:pass@example.com",
            "file:///tmp/mcp",
            "https://example.com?key=secret",
            "https://example.com/mcp#frag",
        ] {
            config.upstreams.insert(
                "test".into(),
                Upstream::Http {
                    url: url.into(),
                    auth: Auth::None,
                    headers: BTreeMap::new(),
                    enabled: true,
                    disclosure: UpstreamDisclosure::Inherit,
                },
            );
            assert!(config.validate().is_err(), "accepted {url}");
        }

        config.upstreams.insert(
            "test".into(),
            Upstream::Http {
                url: "https://mcp.vercel.com".into(),
                auth: Auth::None,
                headers: BTreeMap::from([("Authorization".into(), "Bearer nope".into())]),
                enabled: true,
                disclosure: UpstreamDisclosure::Inherit,
            },
        );
        assert!(config.validate().is_err());
    }

    #[test]
    fn credentials_and_disclosure_defaults_and_round_trip() {
        let legacy: Config =
            toml::from_str("listen = \"127.0.0.1:7811\"\nconcurrency = 32\ntimeout_seconds = 60\n")
                .unwrap();
        assert_eq!(legacy.credentials, Credentials::Vault);
        assert_eq!(legacy.disclosure, Disclosure::Flat);
        assert!(legacy.progressive.is_default());

        let default_toml = toml::to_string(&Config::default()).unwrap();
        assert!(default_toml.contains("credentials = \"file\""));
        assert!(!default_toml.contains("[progressive]"));
        let restored: Config = toml::from_str(&default_toml).unwrap();
        assert_eq!(restored.credentials, Credentials::File);
        assert_eq!(restored.disclosure, Disclosure::Flat);

        let progressive_config = Config {
            disclosure: Disclosure::Progressive,
            progressive: ProgressiveConfig {
                search_tool: "find_tools".into(),
                execute_tool: "run_tool".into(),
                expose_list_servers: true,
                ..ProgressiveConfig::default()
            },
            ..Config::default()
        };
        let progressive_toml = toml::to_string(&progressive_config).unwrap();
        assert!(progressive_toml.contains("disclosure = \"progressive\""));
        assert!(progressive_toml.contains("[progressive]"));
        let restored: Config = toml::from_str(&progressive_toml).unwrap();
        assert_eq!(restored.disclosure, Disclosure::Progressive);
        assert_eq!(restored.progressive.search_tool, "find_tools");
        assert_eq!(restored.progressive.execute_tool, "run_tool");
        assert!(restored.progressive.expose_list_servers);
    }
}
