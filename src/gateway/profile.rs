use std::collections::BTreeMap;

use anyhow::{Result, bail};
use axum::http::request::Parts;
use rmcp::service::{RequestContext, RoleServer};

use crate::config::parse_profile_entry;
use crate::upstream::Connections;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Selection {
    Root,
    Profiles(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Filter {
    All,
    Only(BTreeMap<String, Scope>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scope {
    Server,
    Tools(Vec<String>),
}

impl Selection {
    pub(crate) fn of(context: &RequestContext<RoleServer>) -> Self {
        context
            .extensions
            .get::<Parts>()
            .and_then(|parts| parts.extensions.get::<Self>())
            .cloned()
            .unwrap_or(Self::Root)
    }

    pub(crate) fn parse(segment: Option<&str>) -> Result<Self> {
        let Some(segment) = segment else {
            return Ok(Self::Root);
        };
        let mut names: Vec<String> = Vec::new();
        for part in segment.split('+') {
            if part.is_empty() {
                bail!("profile selection {segment:?} has an empty profile name");
            }
            if !names.iter().any(|name| name == part) {
                names.push(part.to_owned());
            }
        }
        Ok(Self::Profiles(names))
    }

    pub(crate) fn resolve(&self, profiles: &BTreeMap<String, Vec<String>>) -> Result<Filter> {
        let Self::Profiles(names) = self else {
            return Ok(Filter::All);
        };
        let mut scopes: BTreeMap<String, Scope> = BTreeMap::new();
        for name in names {
            let Some(entries) = profiles.get(name) else {
                let known: Vec<&str> = profiles.keys().map(String::as_str).collect();
                let known = if known.is_empty() {
                    "none configured".to_owned()
                } else {
                    known.join(", ")
                };
                bail!("unknown profile {name:?}; available profiles: {known}");
            };
            for entry in entries {
                let (server, glob) = parse_profile_entry(entry)?;
                let scope = scopes
                    .entry(server.to_owned())
                    .or_insert_with(|| Scope::Tools(Vec::new()));
                match (scope, glob) {
                    (scope, None) => *scope = Scope::Server,
                    (Scope::Tools(globs), Some(glob)) => globs.push(glob.to_owned()),
                    (Scope::Server, Some(_)) => {}
                }
            }
        }
        Ok(Filter::Only(scopes))
    }
}

impl Filter {
    pub(crate) fn connections(&self, connections: &Connections) -> Connections {
        connections
            .iter()
            .filter(|(name, _)| self.allows_server(name))
            .map(|(name, connection)| (name.clone(), connection.clone()))
            .collect()
    }

    pub(crate) fn allows_server(&self, server: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(scopes) => scopes.contains_key(server),
        }
    }

    pub(crate) fn allows_tool(&self, server: &str, tool: &str) -> bool {
        let Self::Only(scopes) = self else {
            return true;
        };
        match scopes.get(server) {
            None => false,
            Some(Scope::Server) => true,
            Some(Scope::Tools(globs)) => globs.iter().any(|glob| glob_matches(glob, tool)),
        }
    }
}

pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        let Some(idx) = rest.find(part) else {
            return false;
        };
        rest = &rest[idx + part.len()..];
    }
    rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profiles(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(name, items)| {
                (
                    (*name).to_owned(),
                    items.iter().map(|item| (*item).to_owned()).collect(),
                )
            })
            .collect()
    }

    fn filter(segment: &str, entries: &[(&str, &[&str])]) -> Filter {
        Selection::parse(Some(segment))
            .unwrap()
            .resolve(&profiles(entries))
            .unwrap()
    }

    #[test]
    fn parses_root_single_and_union() {
        assert_eq!(Selection::parse(None).unwrap(), Selection::Root);
        assert_eq!(
            Selection::parse(Some("sre")).unwrap(),
            Selection::Profiles(vec!["sre".into()])
        );
        assert_eq!(
            Selection::parse(Some("sre+analytics+sre")).unwrap(),
            Selection::Profiles(vec!["sre".into(), "analytics".into()])
        );
    }

    #[test]
    fn rejects_empty_segment_and_empty_parts() {
        for segment in ["", "+", "a+", "+b", "a++b"] {
            let err = Selection::parse(Some(segment)).unwrap_err();
            assert!(err.to_string().contains("empty profile name"), "{segment}");
        }
    }

    #[test]
    fn root_allows_everything() {
        let filter = Selection::Root.resolve(&BTreeMap::new()).unwrap();
        assert_eq!(filter, Filter::All);
        assert!(filter.allows_server("any"));
        assert!(filter.allows_tool("any", "tool"));
    }

    #[test]
    fn union_across_profiles() {
        let entries: &[(&str, &[&str])] = &[
            ("sre", &["signoz", "github:list_*"]),
            ("analytics", &["posthog", "github:get_issue"]),
            ("other", &["slack"]),
        ];
        let filter = filter("sre+analytics", entries);
        assert!(filter.allows_server("signoz"));
        assert!(filter.allows_server("posthog"));
        assert!(filter.allows_server("github"));
        assert!(!filter.allows_server("slack"));
        assert!(filter.allows_tool("signoz", "query"));
        assert!(filter.allows_tool("posthog", "insights"));
        assert!(filter.allows_tool("github", "list_prs"));
        assert!(filter.allows_tool("github", "get_issue"));
        assert!(!filter.allows_tool("github", "create_issue"));
        assert!(!filter.allows_tool("slack", "post"));
    }

    #[test]
    fn server_wide_entry_overrides_glob() {
        for order in [["github:list_*", "github"], ["github", "github:list_*"]] {
            let filter = filter("sre", &[("sre", &order)]);
            assert!(filter.allows_tool("github", "create_issue"));
        }
        let filter = filter("a+b", &[("a", &["github:list_*"]), ("b", &["github"])]);
        assert!(filter.allows_tool("github", "create_issue"));
    }

    #[test]
    fn unknown_profile_error_lists_names() {
        let entries = profiles(&[("sre", &["signoz"]), ("analytics", &["posthog"])]);
        let err = Selection::parse(Some("sre+ops"))
            .unwrap()
            .resolve(&entries)
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"ops\""), "{err}");
        assert!(err.contains("analytics, sre"), "{err}");
        let err = Selection::parse(Some("ops"))
            .unwrap()
            .resolve(&BTreeMap::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("none configured"), "{err}");
    }

    #[test]
    fn glob_matching() {
        let cases = [
            ("list_*", "list_issues", true),
            ("list_*", "get_list", false),
            ("*_issue", "get_issue", true),
            ("*_issue", "get_issues", false),
            ("get_*_issue", "get_open_issue", true),
            ("get_*_issue", "get_issue", false),
            ("*a*b*", "xaybz", true),
            ("*a*b*", "xbya", false),
            ("a*b*c", "abc", true),
            ("a*a", "a", false),
            ("exact", "exact", true),
            ("exact", "exactly", false),
            ("*", "", true),
            ("*", "anything", true),
            ("nope", "other", false),
        ];
        for (pattern, text, expected) in cases {
            assert_eq!(glob_matches(pattern, text), expected, "{pattern} {text}");
        }
    }
}
