use std::net::SocketAddr;

use anyhow::{Context, Result, bail};

use super::{Config, Disclosure, Upstream, UpstreamDisclosure};

pub(crate) fn apply(config: &mut Config, key: &str, value: &str) -> Result<()> {
    match key {
        "listen" => {
            config.listen = value
                .parse::<SocketAddr>()
                .context("listen must be a socket address such as 127.0.0.1:7811")?;
        }
        "concurrency" => {
            config.concurrency = value
                .parse::<usize>()
                .context("concurrency must be a positive integer")?;
        }
        "timeout_seconds" => {
            config.timeout_seconds = value
                .parse::<u64>()
                .context("timeout_seconds must be a positive integer")?;
        }
        "disclosure" => {
            config.disclosure = parse_disclosure(value)?;
        }
        "progressive.search_tool" => {
            config.progressive.search_tool = value.to_owned();
        }
        "progressive.execute_tool" => {
            config.progressive.execute_tool = value.to_owned();
        }
        "progressive.expose_list_servers" => {
            config.progressive.expose_list_servers = parse_bool(value, key)?;
        }
        "progressive.expose_describe_tool" => {
            config.progressive.expose_describe_tool = parse_bool(value, key)?;
        }
        "progressive.allow_direct_calls" => {
            config.progressive.allow_direct_calls = parse_bool(value, key)?;
        }
        "progressive.default_limit" => {
            config.progressive.default_limit = value
                .parse::<usize>()
                .context("progressive.default_limit must be an integer between 1 and 100")?;
        }
        "progressive.pinned_tools" => {
            config.progressive.pinned_tools = parse_pinned_tools(value);
        }
        _ => {
            if let Some(rest) = key.strip_prefix("upstreams.") {
                apply_upstream(config, rest, value)?;
            } else {
                bail!(
                    "unknown config key {key}; supported keys: listen, concurrency, timeout_seconds, disclosure, progressive.*, upstreams.<name>.enabled, upstreams.<name>.disclosure"
                );
            }
        }
    }

    Ok(())
}

fn apply_upstream(config: &mut Config, rest: &str, value: &str) -> Result<()> {
    let Some((name, field)) = rest.split_once('.') else {
        bail!("upstream key must be upstreams.<name>.enabled or upstreams.<name>.disclosure");
    };
    let Some(upstream) = config.upstreams.get_mut(name) else {
        bail!("unknown server {name}; run mcp-relay list to see configured servers");
    };

    match field {
        "enabled" => {
            let enabled = parse_bool(value, &format!("upstreams.{name}.enabled"))?;
            match upstream {
                Upstream::Http { enabled: slot, .. } | Upstream::Stdio { enabled: slot, .. } => {
                    *slot = enabled;
                }
            }
        }
        "disclosure" => {
            let mode = parse_upstream_disclosure(value)?;
            match upstream {
                Upstream::Http {
                    disclosure: slot, ..
                }
                | Upstream::Stdio {
                    disclosure: slot, ..
                } => {
                    *slot = mode;
                }
            }
        }
        _ => {
            bail!("unknown upstream field {field}; expected enabled or disclosure");
        }
    }

    Ok(())
}

fn parse_bool(value: &str, key: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Ok(true),
        "false" | "0" | "off" | "no" => Ok(false),
        _ => bail!("{key} must be true or false"),
    }
}

fn parse_disclosure(value: &str) -> Result<Disclosure> {
    match value.to_ascii_lowercase().as_str() {
        "flat" => Ok(Disclosure::Flat),
        "progressive" => Ok(Disclosure::Progressive),
        _ => bail!("disclosure must be flat or progressive"),
    }
}

fn parse_upstream_disclosure(value: &str) -> Result<UpstreamDisclosure> {
    match value.to_ascii_lowercase().as_str() {
        "inherit" => Ok(UpstreamDisclosure::Inherit),
        "flat" => Ok(UpstreamDisclosure::Flat),
        "progressive" => Ok(UpstreamDisclosure::Progressive),
        _ => bail!("upstream disclosure must be inherit, flat, or progressive"),
    }
}

fn parse_pinned_tools(value: &str) -> Vec<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Vec::new();
    }

    trimmed
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::config::Auth;

    #[test]
    fn config_set_toggles_progressive_and_upstream_options() {
        let mut config = Config::default();
        config.upstreams.insert(
            "endurance".into(),
            Upstream::Http {
                url: "https://example.com/mcp".into(),
                auth: Auth::Bearer,
                headers: BTreeMap::new(),
                enabled: true,
                disclosure: UpstreamDisclosure::Inherit,
            },
        );

        apply(&mut config, "disclosure", "progressive").unwrap();
        apply(&mut config, "progressive.search_tool", "find_tools").unwrap();
        apply(&mut config, "progressive.execute_tool", "run_tool").unwrap();
        apply(&mut config, "progressive.expose_list_servers", "true").unwrap();
        apply(&mut config, "progressive.expose_describe_tool", "true").unwrap();
        apply(&mut config, "progressive.allow_direct_calls", "false").unwrap();
        apply(&mut config, "progressive.default_limit", "10").unwrap();
        apply(
            &mut config,
            "progressive.pinned_tools",
            "endurance__ticket_get",
        )
        .unwrap();
        apply(&mut config, "upstreams.endurance.enabled", "false").unwrap();
        apply(&mut config, "upstreams.endurance.disclosure", "flat").unwrap();
        assert!(config.validate().is_ok());

        assert_eq!(config.disclosure, Disclosure::Progressive);
        assert_eq!(config.progressive.search_tool, "find_tools");
        assert_eq!(config.progressive.execute_tool, "run_tool");
        assert!(config.progressive.expose_list_servers);
        assert!(config.progressive.expose_describe_tool);
        assert!(!config.progressive.allow_direct_calls);
        assert_eq!(config.progressive.default_limit, 10);
        assert_eq!(config.progressive.pinned_tools, ["endurance__ticket_get"]);
        assert!(!config.upstreams["endurance"].is_enabled());
        assert_eq!(
            config.upstreams["endurance"].disclosure(),
            UpstreamDisclosure::Flat
        );

        apply(&mut config, "progressive.pinned_tools", "none").unwrap();
        assert!(config.progressive.pinned_tools.is_empty());

        assert!(apply(&mut config, "unknown.key", "1").is_err());
        assert!(apply(&mut config, "disclosure", "invalid").is_err());
        assert!(apply(&mut config, "upstreams.missing.enabled", "false").is_err());
    }
}
