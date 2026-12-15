use rmcp::ErrorData;

pub(crate) const MAX_NAME: usize = 128;

pub(crate) const SCHEME: &str = "mcp-relay://";

pub(crate) const UPSTREAM_SCOPE: &str = "dev.mcp-relay/upstream";

const RAW: &str = "raw/";

pub(crate) fn prefixed(upstream: &str, name: &str) -> String {
    format!("{upstream}__{name}")
}

pub(crate) fn split_name(name: &str) -> Result<(&str, &str), ErrorData> {
    let (upstream, item) = name
        .split_once("__")
        .filter(|(_, item)| !item.is_empty())
        .ok_or_else(|| ErrorData::invalid_params("expected upstream__name", None))?;

    crate::config::valid_name(upstream)
        .map_err(|_| ErrorData::invalid_params("invalid upstream name", None))?;

    Ok((upstream, item))
}

pub(crate) fn resource_uri(upstream: &str, uri: &str) -> String {
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("uri", uri)
        .finish();

    format!("{SCHEME}{upstream}/?{query}")
}

pub(crate) fn template_uri(upstream: &str, template: &str) -> String {
    format!("{SCHEME}{upstream}/{RAW}{template}")
}

pub(crate) fn parse_resource(uri: &str) -> Result<(String, String), ErrorData> {
    if let Some(parsed) = parse_raw(uri) {
        return Ok(parsed);
    }

    parse_wrapped(uri)
}

fn parse_raw(uri: &str) -> Option<(String, String)> {
    let (upstream, rest) = uri.strip_prefix(SCHEME)?.split_once('/')?;
    let original = rest.strip_prefix(RAW)?;
    crate::config::valid_name(upstream).ok()?;

    Some((upstream.to_owned(), original.to_owned()))
}

fn parse_wrapped(uri: &str) -> Result<(String, String), ErrorData> {
    let parsed = url::Url::parse(uri)
        .map_err(|_| ErrorData::invalid_params("invalid relay resource URI", None))?;

    if parsed.scheme() != "mcp-relay"
        || parsed.path() != "/"
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return Err(ErrorData::invalid_params(
            "invalid relay resource URI",
            None,
        ));
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| ErrorData::invalid_params("resource upstream missing", None))?;
    crate::config::valid_name(host)
        .map_err(|_| ErrorData::invalid_params("invalid resource upstream", None))?;
    let pairs: Vec<_> = parsed.query_pairs().collect();
    if pairs.len() != 1 || pairs[0].0 != "uri" {
        return Err(ErrorData::invalid_params("resource URI missing", None));
    }

    Ok((host.to_owned(), pairs[0].1.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::{any, proptest};

    fn expand(template: &str, variable: &str, value: &str) -> String {
        let simple: String = url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
        template
            .replace(&format!("{{+{variable}}}"), value)
            .replace(&format!("{{{variable}}}"), &simple)
    }

    proptest! {
        #[test]
        fn arbitrary_resource_uris_round_trip(uri in ".{0,2048}") {
            let wrapped = resource_uri("upstream-1", &uri);
            let parsed = parse_resource(&wrapped).unwrap();
            proptest::prop_assert_eq!(parsed, ("upstream-1".to_owned(), uri));
        }

        #[test]
        fn arbitrary_templates_round_trip_verbatim(template in ".{0,2048}") {
            let wrapped = template_uri("upstream-1", &template);
            let parsed = parse_resource(&wrapped).unwrap();
            proptest::prop_assert_eq!(parsed, ("upstream-1".to_owned(), template));
        }

        #[test]
        fn expanded_templates_route_to_the_expanded_original(
            prefix in "[a-z]{1,8}://[a-zA-Z0-9/._-]{0,32}",
            suffix in "[a-zA-Z0-9/?=&._-]{0,32}",
            value in ".{0,256}",
            reserved in any::<bool>(),
        ) {
            let template = if reserved {
                format!("{prefix}{{+path}}{suffix}")
            } else {
                format!("{prefix}{{path}}{suffix}")
            };
            let expanded = expand(&template_uri("upstream-1", &template), "path", &value);
            let parsed = parse_resource(&expanded).unwrap();
            proptest::prop_assert_eq!(parsed, ("upstream-1".to_owned(), expand(&template, "path", &value)));
        }

        #[test]
        fn untrusted_names_never_panic(name in any::<String>()) {
            let _ = split_name(&name);
            let _ = parse_resource(&name);
        }
    }

    #[test]
    fn routing_preserves_upstream_underscores() {
        assert_eq!(
            split_name("git__get__issue").unwrap(),
            ("git", "get__issue")
        );

        for name in ["git", "git__", "../git__read"] {
            assert!(split_name(name).is_err());
        }
    }

    #[test]
    fn prefixed_names_split_back_into_their_parts() {
        let name = prefixed("git", "read");
        assert_eq!(split_name(&name).unwrap(), ("git", "read"));
    }

    #[test]
    fn raw_scheme_requires_a_valid_upstream() {
        for uri in [
            "mcp-relay://UP/raw/x",
            "mcp-relay:///raw/x",
            "mcp-relay://up/rawx",
            "mcp-relay://a_b/?uri=file:///x",
            "mcp-relay://127.0.0.1/?uri=file:///x",
        ] {
            assert!(parse_resource(uri).is_err(), "{uri}");
        }
    }
}
