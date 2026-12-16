use std::collections::BTreeMap;

use anyhow::{Result, anyhow, bail};

use super::{Upstream, valid_name};

const RESERVED: [&str; 2] = ["health", crate::relay::ACCESS_NAME];

pub(crate) fn parse_entry(entry: &str) -> Result<(&str, Option<&str>)> {
    let Some((server, glob)) = entry.split_once(':') else {
        return Ok((entry, None));
    };
    if glob.is_empty() || glob.chars().any(char::is_whitespace) {
        bail!("tool glob in {entry:?} must be non-empty and contain no whitespace");
    }
    Ok((server, Some(glob)))
}

pub(crate) fn strip_server(profiles: &mut BTreeMap<String, Vec<String>>, server: &str) {
    for entries in profiles.values_mut() {
        entries.retain(|entry| entry.split(':').next() != Some(server));
    }
}

pub(crate) fn validate(
    profiles: &BTreeMap<String, Vec<String>>,
    upstreams: &BTreeMap<String, Upstream>,
) -> Result<()> {
    for (name, entries) in profiles {
        if name.contains('+') {
            bail!("profile name {name:?} cannot contain '+', the URL union separator");
        }
        valid_name(name).map_err(|_| {
            anyhow!("profile name {name:?} must contain 1-32 lowercase letters, digits, or hyphens")
        })?;
        if RESERVED.contains(&name.as_str()) {
            bail!("profile name {name:?} is reserved");
        }
        for entry in entries {
            let (server, _) =
                parse_entry(entry).map_err(|err| anyhow!("profile {name:?}: {err}"))?;
            if !upstreams.contains_key(server) {
                bail!("profile {name:?} references unknown server {server:?}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, UpstreamDisclosure};

    fn config(profiles: &[(&str, &[&str])]) -> Config {
        let stdio = || Upstream::Stdio {
            command: "true".into(),
            args: Vec::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Inherit,
        };
        Config {
            upstreams: BTreeMap::from([("signoz".into(), stdio()), ("cloudflare".into(), stdio())]),
            profiles: profiles
                .iter()
                .map(|(k, v)| ((*k).into(), v.iter().map(|e| (*e).into()).collect()))
                .collect(),
            ..Config::default()
        }
    }

    fn rejection(cfg: &Config) -> String {
        let text = toml::to_string_pretty(cfg).unwrap();
        assert!(Config::parse(text.as_bytes()).is_err());
        cfg.validate().unwrap_err().to_string()
    }

    #[test]
    fn parse_entry_splits_on_first_colon() {
        assert_eq!(parse_entry("signoz").unwrap(), ("signoz", None));
        assert_eq!(
            parse_entry("cloudflare:dns_*").unwrap(),
            ("cloudflare", Some("dns_*"))
        );
        assert_eq!(parse_entry("a:b:c").unwrap(), ("a", Some("b:c")));
        assert!(parse_entry("cloudflare:").is_err());
        assert!(parse_entry("cloudflare:dns *").is_err());
    }

    #[test]
    fn profiles_round_trip_through_config() {
        let cfg = config(&[("sre", &["signoz", "cloudflare:dns_*"])]);
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("[profiles]"));
        let restored = Config::parse(text.as_bytes()).unwrap();
        assert_eq!(restored.profiles, cfg.profiles);
        assert_eq!(
            restored.profiles["sre"],
            vec!["signoz".to_string(), "cloudflare:dns_*".to_string()]
        );
    }

    #[test]
    fn missing_or_empty_profiles_are_omitted() {
        let legacy =
            Config::parse(b"listen = \"127.0.0.1:7811\"\nconcurrency = 32\ntimeout_seconds = 60\n")
                .unwrap();
        assert!(legacy.profiles.is_empty());
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!text.contains("profiles"));
    }

    #[test]
    fn rejects_invalid_profiles() {
        assert!(rejection(&config(&[("sre", &["posthog"])])).contains("unknown server"));
        assert!(rejection(&config(&[("SRE", &["signoz"])])).contains("lowercase"));
        assert!(rejection(&config(&[("s_re", &["signoz"])])).contains("lowercase"));
        assert!(rejection(&config(&[("sre+analytics", &["signoz"])])).contains("union"));
        assert!(rejection(&config(&[("health", &["signoz"])])).contains("reserved"));
        assert!(rejection(&config(&[("relay-access", &["signoz"])])).contains("reserved"));
        assert!(rejection(&config(&[("sre", &["cloudflare:"])])).contains("non-empty"));
        assert!(rejection(&config(&[("sre", &["cloudflare:a b"])])).contains("whitespace"));
    }

    #[test]
    fn strip_server_drops_bare_and_glob_entries() {
        let mut cfg = config(&[
            ("sre", &["signoz", "cloudflare:dns_*", "signoz:query_*"]),
            ("ops", &["signoz:logs"]),
        ]);
        strip_server(&mut cfg.profiles, "signoz");
        assert_eq!(cfg.profiles["sre"], vec!["cloudflare:dns_*".to_string()]);
        assert!(cfg.profiles["ops"].is_empty());
        strip_server(&mut cfg.profiles, "cloud");
        assert_eq!(cfg.profiles["sre"], vec!["cloudflare:dns_*".to_string()]);
    }

    #[tokio::test]
    async fn save_rejects_invalid_profile() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(&[("health", &["signoz"])]);
        assert!(cfg.save(dir.path()).await.is_err());
        assert!(!dir.path().join("config.toml").exists());
    }
}
