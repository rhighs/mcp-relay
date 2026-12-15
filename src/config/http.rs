use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use reqwest::header::{HeaderName, HeaderValue};

const MAX_HEADER_NAME_LEN: usize = 128;

const MAX_HEADER_VALUE_LEN: usize = 16 * 1024;

const MAX_HEADERS: usize = 64;

const SECRET_QUERY_KEYS: &[&str] = &[
    "token",
    "key",
    "apikey",
    "secret",
    "password",
    "passwd",
    "auth",
    "authorization",
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "authtoken",
    "bearer",
    "bearertoken",
    "clientsecret",
    "apisecret",
    "xapikey",
    "secretkey",
    "privatekey",
    "accesskey",
];

const FORBIDDEN_HEADERS: &[&str] = &[
    "accept",
    "authorization",
    "connection",
    "content-length",
    "content-type",
    "host",
    "keep-alive",
    "last-event-id",
    "mcp-method",
    "mcp-name",
    "mcp-protocol-version",
    "mcp-session-id",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

const FORBIDDEN_HEADER_PREFIXES: &[&str] = &["mcp-param-"];

fn is_loopback_host(url: &url::Url) -> bool {
    url.host_str()
        .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]")
}

fn is_loopback_http(url: &url::Url) -> bool {
    url.scheme() == "http" && is_loopback_host(url)
}

fn is_https_or_loopback(url: &url::Url) -> bool {
    url.scheme() == "https" || is_loopback_http(url)
}

pub(crate) fn validate_oauth_endpoint(
    upstream_url: &str,
    endpoint: &str,
    label: &str,
) -> Result<url::Url> {
    if endpoint.chars().any(char::is_control) {
        bail!("{label} cannot contain control characters");
    }

    let upstream = url::Url::parse(upstream_url).context("invalid upstream URL")?;
    let parsed = url::Url::parse(endpoint).with_context(|| format!("invalid {label}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("{label} cannot contain credentials");
    }
    if parsed.fragment().is_some() {
        bail!("{label} cannot contain a fragment");
    }

    let allow_loopback = is_loopback_http(&upstream);
    if parsed.scheme() != "https" && !(allow_loopback && is_loopback_http(&parsed)) {
        if allow_loopback {
            bail!("{label} requires HTTPS, except loopback HTTP");
        }
        bail!("{label} requires HTTPS");
    }

    Ok(parsed)
}

pub(crate) fn validate_url(raw: &str) -> Result<()> {
    if raw.chars().any(char::is_control) {
        bail!("upstream URL cannot contain control characters");
    }

    let url = url::Url::parse(raw).context("invalid upstream URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!(
            "upstream URLs cannot contain credentials; use --auth bearer with mcp-relay auth set, or --auth oauth with mcp-relay auth login"
        );
    }
    if url.fragment().is_some() {
        bail!("upstream URLs cannot contain fragments");
    }
    if !is_https_or_loopback(&url) {
        bail!("upstreams require HTTPS, except loopback HTTP");
    }

    if let Some(query) = url.query() {
        for part in query.split(['&', ';']) {
            if part.is_empty() {
                continue;
            }
            for (key, _) in url::form_urlencoded::parse(part.as_bytes()) {
                if is_secret_query_key(&key) {
                    bail!(
                        "upstream URL cannot contain secret-like query parameters; use --auth bearer with mcp-relay auth set, --auth oauth with mcp-relay auth login, or secret headers with mcp-relay auth set --header"
                    );
                }
            }
        }
    }

    Ok(())
}

pub(crate) fn validate_header_name(name: &str) -> Result<HeaderName> {
    if name.is_empty() || name.len() > MAX_HEADER_NAME_LEN {
        bail!("HTTP header name must be 1-{MAX_HEADER_NAME_LEN} bytes");
    }
    if name.chars().any(char::is_control) || name.bytes().any(|b| b.is_ascii_whitespace()) {
        bail!("HTTP header name cannot contain whitespace or control characters");
    }

    let parsed = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| anyhow::anyhow!("invalid HTTP header name {name:?}"))?;

    if is_forbidden_header(parsed.as_str()) {
        bail!("HTTP header {name} is reserved and cannot be configured as a custom header");
    }

    Ok(parsed)
}

pub(crate) fn validate_header_value(value: &str) -> Result<HeaderValue> {
    if value.len() > MAX_HEADER_VALUE_LEN {
        bail!("HTTP header value exceeds {MAX_HEADER_VALUE_LEN} bytes");
    }
    if value.chars().any(char::is_control) {
        bail!("HTTP header value cannot contain control characters");
    }

    HeaderValue::from_str(value).map_err(|_| anyhow::anyhow!("invalid HTTP header value"))
}

pub(crate) fn validate_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    if headers.len() > MAX_HEADERS {
        bail!("at most {MAX_HEADERS} custom HTTP headers are supported per upstream");
    }

    let mut seen = HashSet::with_capacity(headers.len());
    for (name, value) in headers {
        let canonical = validate_header_name(name)?;
        validate_header_value(value)?;
        if !seen.insert(canonical) {
            bail!("duplicate HTTP header {name} (header names are case-insensitive)");
        }
    }

    Ok(())
}

pub(crate) fn merge_headers(
    config_headers: &BTreeMap<String, String>,
    secret_headers: &BTreeMap<String, String>,
) -> Result<HashMap<HeaderName, HeaderValue>> {
    validate_headers(config_headers)?;
    validate_headers(secret_headers)?;

    let mut merged = HashMap::with_capacity(config_headers.len() + secret_headers.len());
    for (name, value) in config_headers {
        merged.insert(validate_header_name(name)?, validate_header_value(value)?);
    }
    for (name, value) in secret_headers {
        let mut header_value = validate_header_value(value)?;
        header_value.set_sensitive(true);
        merged.insert(validate_header_name(name)?, header_value);
    }

    if merged.len() > MAX_HEADERS {
        bail!("at most {MAX_HEADERS} custom HTTP headers are supported per upstream");
    }

    Ok(merged)
}

fn is_secret_query_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|ch| !matches!(ch, '-' | '_') && !ch.is_ascii_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    SECRET_QUERY_KEYS.contains(&normalized.as_str())
}

fn is_forbidden_header(canonical: &str) -> bool {
    FORBIDDEN_HEADERS.contains(&canonical)
        || FORBIDDEN_HEADER_PREFIXES
            .iter()
            .any(|prefix| canonical.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_allows_non_secret_queries_and_rejects_unsafe_forms() {
        for valid in [
            "https://mcp.example.com/mcp",
            "https://mcp.example.com/mcp?toolsets=issues&readonly=true",
            "https://mcp.example.com/mcp?project_key=ENG&author=alice&keyboard=us",
            "http://127.0.0.1:8080/mcp?mode=readonly&flag",
            "http://localhost:3000/mcp?workspace=dev",
            "http://[::1]:3000/mcp?version=2",
        ] {
            assert!(validate_url(valid).is_ok(), "rejected {valid}");
        }

        for invalid in [
            "http://example.com/mcp",
            "file:///tmp/mcp",
            "https://user:pass@example.com/mcp",
            "https://user@example.com/mcp",
            "https://:pass@example.com/mcp",
            "https://example.com/mcp#fragment",
            "https://example.com/mcp?toolsets=issues#frag",
            "https://example.com/mcp\r\nX-Evil: 1",
            "https://example.com/mcp\n",
            "https://example.com/mcp?token=abc",
            "https://example.com/mcp?key=abc",
            "https://example.com/mcp?api_key=abc",
            "https://example.com/mcp?apikey=abc",
            "https://example.com/mcp?secret=abc",
            "https://example.com/mcp?password=abc",
            "https://example.com/mcp?auth=abc",
            "https://example.com/mcp?access_token=abc",
            "https://example.com/mcp?API-KEY=abc",
            "https://example.com/mcp?Access-Token=abc",
            "https://example.com/mcp?api%5Fkey=abc",
            "https://example.com/mcp?%74%6f%6b%65%6e=abc",
            "https://example.com/mcp?access%2Dtoken=abc",
            "https://example.com/mcp?toolsets=issues&SECRET=abc",
            "https://example.com/mcp?toolsets=issues;token=abc",
        ] {
            assert!(validate_url(invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn header_validation_enforces_syntax_forbidden_list_and_case_insensitive_uniqueness() {
        let mut valid = BTreeMap::new();
        valid.insert("X-Tenant-Id".into(), "acme-corp".into());
        valid.insert("X-Api-Key".into(), "ApiKey 12345".into());
        valid.insert("Accept-Language".into(), "en-US".into());
        assert!(validate_headers(&valid).is_ok());

        for forbidden in [
            "Authorization",
            "authorization",
            "Proxy-Authorization",
            "Host",
            "Content-Length",
            "Content-Type",
            "Accept",
            "Connection",
            "Keep-Alive",
            "Proxy-Authenticate",
            "Proxy-Connection",
            "TE",
            "Trailer",
            "Transfer-Encoding",
            "Upgrade",
            "Mcp-Session-Id",
            "MCP-Protocol-Version",
            "Last-Event-Id",
            "Mcp-Method",
            "Mcp-Name",
            "Mcp-Param-Foo",
        ] {
            assert!(
                validate_header_name(forbidden).is_err(),
                "accepted forbidden header {forbidden}"
            );
        }

        for bad_name in [
            "",
            "X Bad",
            "X:Bad",
            "X-Bad\r\nInjected",
            "X-Bad\n",
            "X-Bad\0",
        ] {
            assert!(
                validate_header_name(bad_name).is_err(),
                "accepted invalid header name {bad_name:?}"
            );
        }

        for bad_value in ["ok\r\nEvil: 1", "line1\nline2", "has\0null", "has\ttab"] {
            let err = validate_header_value(bad_value).unwrap_err();
            assert!(!err.to_string().contains("Evil"));
        }

        let mut dup = BTreeMap::new();
        dup.insert("X-Tenant".into(), "one".into());
        dup.insert("x-tenant".into(), "two".into());
        assert!(validate_headers(&dup).is_err());
    }

    #[test]
    fn merge_headers_marks_secrets_sensitive_and_overrides_config_case_insensitively() {
        let mut config = BTreeMap::new();
        config.insert("X-Tenant".into(), "acme".into());
        config.insert("X-Shared".into(), "from-config".into());

        let mut secret = BTreeMap::new();
        secret.insert("x-shared".into(), "from-secret".into());
        secret.insert("X-Api-Key".into(), "top-secret".into());

        let merged = merge_headers(&config, &secret).unwrap();
        let tenant = &merged[&HeaderName::from_static("x-tenant")];
        assert_eq!(tenant, "acme");
        assert!(!tenant.is_sensitive());

        let shared = &merged[&HeaderName::from_static("x-shared")];
        assert_eq!(shared, "from-secret");
        assert!(shared.is_sensitive());

        let api_key = &merged[&HeaderName::from_static("x-api-key")];
        assert_eq!(api_key, "top-secret");
        assert!(api_key.is_sensitive());
    }

    #[test]
    fn oauth_endpoint_validation_enforces_https_and_upstream_loopback_scope() {
        let https_upstream = "https://mcp.example.com/mcp";
        for valid in [
            "https://auth.example/token",
            "https://auth.example/authorize?state=1&scope=read",
        ] {
            assert!(
                validate_oauth_endpoint(https_upstream, valid, "endpoint").is_ok(),
                "rejected {valid}"
            );
        }

        for invalid in [
            "http://auth.example/token",
            "http://attacker.example/token",
            "http://localhost:8080/token",
            "http://127.0.0.1:8080/token",
            "http://[::1]:8080/token",
            "https://user:pass@auth.example/token",
            "https://user@auth.example/token",
            "https://:pass@auth.example/token",
            "https://auth.example/token#frag",
            "https://auth.example/token\r\nX-Evil: 1",
            "https://auth.example/token\n",
            "file://attacker.example/share/x",
            "javascript:alert(1)",
        ] {
            assert!(
                validate_oauth_endpoint(https_upstream, invalid, "endpoint").is_err(),
                "accepted {invalid} for HTTPS upstream"
            );
        }

        assert!(
            validate_oauth_endpoint(
                "https://localhost:8443/mcp",
                "http://localhost:8080/token",
                "endpoint",
            )
            .is_err()
        );

        let loopback_upstream = "http://127.0.0.1:9000/mcp";
        for valid in [
            "https://auth.example/token",
            "http://localhost:8080/token",
            "http://127.0.0.1:8080/token",
            "http://[::1]:8080/token",
        ] {
            assert!(
                validate_oauth_endpoint(loopback_upstream, valid, "endpoint").is_ok(),
                "rejected {valid} for loopback upstream"
            );
        }

        for invalid in [
            "http://auth.example/token",
            "http://127.0.0.2:8080/token",
            "http://localhost.attacker.example/token",
            "http://user@127.0.0.1:8080/token",
            "http://127.0.0.1:8080/token#frag",
            "http://127.0.0.1:8080/token\n",
            "file://attacker.example/share/x",
        ] {
            assert!(
                validate_oauth_endpoint(loopback_upstream, invalid, "endpoint").is_err(),
                "accepted {invalid} for loopback upstream"
            );
        }
    }
}
