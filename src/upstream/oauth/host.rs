use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;

use anyhow::{Result, bail};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

const CLOUD_METADATA_HOSTS: &[&str] = &[
    "metadata",
    "metadata.google.internal",
    "metadata.azure.internal",
];

const PROXY_ENV_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AddressClass {
    Public,
    Loopback,
    Private,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopbackPolicy {
    Disallow,
    Allow,
}

#[derive(Debug, Clone)]
pub(super) struct IssuerAddressResolver {
    loopback: LoopbackPolicy,
    unfiltered_hosts: Arc<[String]>,
}

impl IssuerAddressResolver {
    pub(super) fn for_upstream(upstream: &url::Url) -> Self {
        let loopback = if is_loopback_url_host(upstream) {
            LoopbackPolicy::Allow
        } else {
            LoopbackPolicy::Disallow
        };
        Self {
            loopback,
            unfiltered_hosts: proxy_hosts(),
        }
    }

    pub(super) fn allows_ip(&self, addr: IpAddr) -> bool {
        match classify_ip(addr) {
            AddressClass::Public => true,
            AddressClass::Loopback => self.loopback == LoopbackPolicy::Allow,
            AddressClass::Private | AddressClass::Blocked => false,
        }
    }
}

impl Resolve for IssuerAddressResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let this = self.clone();
        Box::pin(async move {
            let host = normalize_host(name.as_str());
            let lookup = host.clone();
            let resolved: Vec<SocketAddr> =
                tokio::task::spawn_blocking(move || (lookup.as_str(), 0).to_socket_addrs())
                    .await??
                    .collect();
            if this.unfiltered_hosts.contains(&host) {
                let addrs: Addrs = Box::new(resolved.into_iter());
                return Ok(addrs);
            }
            let allowed: Vec<SocketAddr> = resolved
                .into_iter()
                .filter(|addr| this.allows_ip(addr.ip()))
                .collect();
            if allowed.is_empty() {
                return Err(format!(
                    "no address of `{host}` is allowed for OAuth metadata verification"
                )
                .into());
            }
            let addrs: Addrs = Box::new(allowed.into_iter());
            Ok(addrs)
        })
    }
}

pub(super) fn validate_issuer_host(upstream: &url::Url, issuer: &url::Url) -> Result<()> {
    let Some(host) = issuer.host() else {
        bail!("OAuth issuer must include a host");
    };
    match host {
        url::Host::Domain(domain) => {
            let normalized = normalize_host(domain);
            if CLOUD_METADATA_HOSTS.contains(&normalized.as_str()) {
                bail!("OAuth issuer host is not allowed");
            }
            if is_loopback_domain(&normalized) && !is_loopback_url_host(upstream) {
                bail!("OAuth issuer host cannot be loopback for a non-loopback upstream");
            }
            Ok(())
        }
        url::Host::Ipv4(addr) => validate_issuer_ip(upstream, issuer, IpAddr::V4(addr)),
        url::Host::Ipv6(addr) => validate_issuer_ip(upstream, issuer, IpAddr::V6(addr)),
    }
}

pub(super) fn is_same_origin(left: &url::Url, right: &url::Url) -> bool {
    left.scheme() == right.scheme()
        && left
            .host_str()
            .zip(right.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        && left.port_or_known_default() == right.port_or_known_default()
}

pub(super) fn classify_ip(addr: IpAddr) -> AddressClass {
    match addr {
        IpAddr::V4(v4) => classify_ipv4(v4),
        IpAddr::V6(v6) => classify_ipv6(v6),
    }
}

fn validate_issuer_ip(upstream: &url::Url, issuer: &url::Url, addr: IpAddr) -> Result<()> {
    match classify_ip(addr) {
        AddressClass::Public => Ok(()),
        AddressClass::Loopback if is_loopback_url_host(upstream) => Ok(()),
        AddressClass::Private if issuer.scheme() == "https" && is_same_origin(upstream, issuer) => {
            Ok(())
        }
        AddressClass::Loopback => {
            bail!("OAuth issuer host cannot be loopback for a non-loopback upstream")
        }
        AddressClass::Private => bail!("OAuth issuer host cannot be a private address"),
        AddressClass::Blocked => bail!("OAuth issuer host address is not allowed"),
    }
}

fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn is_loopback_domain(domain: &str) -> bool {
    let normalized = normalize_host(domain);
    normalized == "localhost" || normalized.ends_with(".localhost")
}

fn is_loopback_url_host(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => is_loopback_domain(domain),
        Some(url::Host::Ipv4(v4)) => v4.is_loopback(),
        Some(url::Host::Ipv6(v6)) => classify_ipv6(v6) == AddressClass::Loopback,
        None => false,
    }
}

fn embedded_ipv4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    let [a, b, c, d, e, f, g, h] = addr.segments();
    let low = Ipv4Addr::from((u32::from(g) << 16) | u32::from(h));
    match [a, b, c, d, e, f] {
        [0, 0, 0, 0, 0, 0xffff] | [0x64, 0xff9b, 0, 0, 0, 0] => Some(low),
        [0, 0, 0, 0, 0, 0] if !addr.is_loopback() && !addr.is_unspecified() => Some(low),
        [0x2002, ..] => Some(Ipv4Addr::from((u32::from(b) << 16) | u32::from(c))),
        _ => None,
    }
}

fn classify_ipv4(addr: Ipv4Addr) -> AddressClass {
    let octets = addr.octets();
    if addr.is_loopback() {
        AddressClass::Loopback
    } else if addr.is_private() || (octets[0] == 100 && (64..=127).contains(&octets[1])) {
        AddressClass::Private
    } else if addr.is_link_local()
        || addr.is_broadcast()
        || addr.is_unspecified()
        || addr.is_multicast()
        || octets[0] == 0
        || (octets[0] == 198 && matches!(octets[1], 18 | 19))
        || octets[0] >= 240
    {
        AddressClass::Blocked
    } else {
        AddressClass::Public
    }
}

fn classify_ipv6(addr: Ipv6Addr) -> AddressClass {
    if let Some(embedded) = embedded_ipv4(addr) {
        return classify_ipv4(embedded);
    }

    let segments = addr.segments();
    if addr.is_loopback() {
        AddressClass::Loopback
    } else if (segments[0] & 0xfe00) == 0xfc00 {
        AddressClass::Private
    } else if addr.is_unspecified()
        || addr.is_multicast()
        || (segments[0] & 0xffc0) == 0xfe80
        || segments[..2] == [0x2001, 0]
        || segments[..3] == [0x64, 0xff9b, 1]
    {
        AddressClass::Blocked
    } else {
        AddressClass::Public
    }
}

fn proxy_hosts() -> Arc<[String]> {
    PROXY_ENV_VARS
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .filter_map(|proxy| {
            let proxy = proxy.trim();
            if proxy.is_empty() {
                return None;
            }
            let with_scheme = if proxy.contains("://") {
                proxy.to_owned()
            } else {
                format!("http://{proxy}")
            };
            url::Url::parse(&with_scheme)
                .ok()?
                .host_str()
                .map(normalize_host)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuer_host_policy_and_address_resolver_block_ssrf_targets() {
        let public = url::Url::parse("https://mcp.example/mcp").unwrap();
        for ok in [
            "https://idp.example",
            "https://93.184.216.34",
            "https://[2606:4700::1111]",
        ] {
            assert!(
                validate_issuer_host(&public, &url::Url::parse(ok).unwrap()).is_ok(),
                "rejected {ok}"
            );
        }
        for bad in [
            "https://127.0.0.1",
            "https://127.0.0.2:8443",
            "https://[::1]:8443",
            "https://[::ffff:127.0.0.1]",
            "https://localhost",
            "https://LOCALHOST.:8443",
            "https://auth.localhost",
            "https://10.0.0.1",
            "https://172.16.0.1",
            "https://192.168.1.1",
            "https://100.64.0.1",
            "https://[fd00::1]",
            "https://169.254.169.254",
            "https://[::ffff:169.254.169.254]",
            "https://[fe80::1]",
            "https://0.0.0.0",
            "https://[::]",
            "https://198.18.0.1",
            "https://[64:ff9b::a9fe:a9fe]",
            "https://[2002:a9fe:a9fe::]",
            "https://[2001:0:4136:e378::1]",
            "https://metadata",
            "https://metadata.google.internal",
            "https://metadata.azure.internal",
        ] {
            assert!(
                validate_issuer_host(&public, &url::Url::parse(bad).unwrap()).is_err(),
                "accepted {bad}"
            );
        }

        let private = url::Url::parse("https://10.0.0.4/mcp").unwrap();
        assert!(
            validate_issuer_host(&private, &url::Url::parse("https://10.0.0.4").unwrap()).is_ok()
        );
        for bad in [
            "https://10.0.0.5",
            "https://127.0.0.1",
            "https://169.254.169.254",
        ] {
            assert!(
                validate_issuer_host(&private, &url::Url::parse(bad).unwrap()).is_err(),
                "accepted {bad}"
            );
        }

        let loopback = url::Url::parse("http://127.0.0.1:9000/mcp").unwrap();
        for ok in [
            "http://127.0.0.1:9001",
            "http://localhost:9001",
            "http://[::1]:9001",
            "https://idp.example",
        ] {
            assert!(
                validate_issuer_host(&loopback, &url::Url::parse(ok).unwrap()).is_ok(),
                "rejected {ok}"
            );
        }
        for bad in [
            "https://10.0.0.1",
            "https://169.254.169.254",
            "https://metadata.google.internal",
        ] {
            assert!(
                validate_issuer_host(&loopback, &url::Url::parse(bad).unwrap()).is_err(),
                "accepted {bad}"
            );
        }

        let pub_resolver = IssuerAddressResolver::for_upstream(&public);
        assert!(pub_resolver.allows_ip("93.184.216.34".parse::<IpAddr>().unwrap()));
        for ip in ["127.0.0.1", "::1", "10.0.0.1", "169.254.169.254", "fd00::1"] {
            assert!(!pub_resolver.allows_ip(ip.parse::<IpAddr>().unwrap()));
        }

        let lo_resolver = IssuerAddressResolver::for_upstream(&loopback);
        for ip in ["127.0.0.1", "::1", "93.184.216.34"] {
            assert!(lo_resolver.allows_ip(ip.parse::<IpAddr>().unwrap()));
        }
        for ip in ["10.0.0.1", "169.254.169.254", "fe80::1"] {
            assert!(!lo_resolver.allows_ip(ip.parse::<IpAddr>().unwrap()));
        }
    }
}
