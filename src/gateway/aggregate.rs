use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use anyhow::Result;
use rmcp::ErrorData;
use rmcp::model::{Prompt, RequestMetaObject, Resource, ResourceTemplate, Tool};
use rmcp::service::{Peer, RoleClient};

use super::failure::{Relay, Scope, classify};
use super::profile::Filter;
use super::surface::Surface;
use crate::naming::{MAX_NAME, UPSTREAM_SCOPE, prefixed, resource_uri, template_uri};
use crate::upstream::{Connection, Connections, InFlightGuard};
use crate::vault::Vault;

const MAX_ITEMS: usize = 10_000;

const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) trait Item: Sized + Send + 'static {
    fn fetch(peer: Peer<RoleClient>) -> impl Future<Output = Result<Vec<Self>>> + Send;

    fn qualify(&mut self, upstream: &str) -> bool;

    fn allowed(&self, _upstream: &str, _filter: &Filter) -> bool {
        true
    }
}

impl Item for Tool {
    async fn fetch(peer: Peer<RoleClient>) -> Result<Vec<Self>> {
        crate::catalogue::tools(&peer).await
    }

    fn qualify(&mut self, upstream: &str) -> bool {
        self.name = prefixed(upstream, &self.name).into();
        self.name.len() <= MAX_NAME
    }

    fn allowed(&self, upstream: &str, filter: &Filter) -> bool {
        filter.allows_tool(upstream, &self.name)
    }
}

impl Item for Prompt {
    async fn fetch(peer: Peer<RoleClient>) -> Result<Vec<Self>> {
        crate::catalogue::prompts(&peer).await
    }

    fn qualify(&mut self, upstream: &str) -> bool {
        self.name = prefixed(upstream, &self.name);
        self.name.len() <= MAX_NAME
    }
}

impl Item for Resource {
    async fn fetch(peer: Peer<RoleClient>) -> Result<Vec<Self>> {
        crate::catalogue::resources(&peer).await
    }

    fn qualify(&mut self, upstream: &str) -> bool {
        self.uri = resource_uri(upstream, &self.uri);
        true
    }
}

impl Item for ResourceTemplate {
    async fn fetch(peer: Peer<RoleClient>) -> Result<Vec<Self>> {
        crate::catalogue::templates(&peer).await
    }

    fn qualify(&mut self, upstream: &str) -> bool {
        self.uri_template = template_uri(upstream, &self.uri_template);
        true
    }
}

#[derive(Debug)]
pub(super) struct Target {
    pub(super) name: String,
    pub(super) connection: Connection,
    _in_flight: InFlightGuard,
}

impl Target {
    pub(super) fn tracked(name: &str, connection: &Connection) -> Self {
        let in_flight = connection.track();
        Self {
            name: name.to_owned(),
            connection: connection.clone(),
            _in_flight: in_flight,
        }
    }
}

#[derive(Debug)]
pub(super) enum Targets {
    All(Vec<Target>),
    One(Target),
}

#[derive(Debug)]
pub(super) struct Collected<T> {
    pub(super) batches: BTreeMap<String, Vec<T>>,
    pub(super) unavailable: Vec<String>,
}

pub(super) fn targets(
    connections: &Connections,
    meta: &RequestMetaObject,
) -> Result<Targets, ErrorData> {
    let Some(scope) = meta.get(UPSTREAM_SCOPE) else {
        let entries = connections
            .iter()
            .map(|(name, connection)| Target::tracked(name, connection))
            .collect();
        return Ok(Targets::All(entries));
    };

    let (name, connection) = scope
        .as_str()
        .and_then(|name| connections.get_key_value(name))
        .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))?;

    Ok(Targets::One(Target::tracked(name, connection)))
}

pub(super) async fn collect<T: Item>(
    targets: Targets,
    filter: &Filter,
    vault: &Vault,
    timeout: Duration,
    surface: Surface,
) -> Result<Collected<T>, ErrorData> {
    let limit = timeout.min(UPSTREAM_TIMEOUT);
    let (entries, scoped) = match targets {
        Targets::All(entries) => (entries, false),
        Targets::One(entry) => (vec![entry], true),
    };

    let mut fetches = tokio::task::JoinSet::new();
    for Target {
        name,
        connection,
        _in_flight,
    } in entries
    {
        let vault = vault.clone();
        fetches.spawn(async move {
            let _in_flight = _in_flight;
            let fetched = tokio::time::timeout(limit, async {
                let peer = connection.peer(&vault, &name).await?;
                T::fetch(peer).await
            })
            .await;

            (
                name,
                fetched.map_err(anyhow::Error::from).and_then(|items| items),
            )
        });
    }

    let mut batches = BTreeMap::new();
    let mut unavailable = Vec::new();
    while let Some(joined) = fetches.join_next().await {
        let (name, fetched) = joined
            .map_err(|_| Relay::Unavailable.error("upstream unavailable; run mcp-relay doctor"))?;

        match fetched {
            Ok(mut items) => {
                items.retain(|item| item.allowed(&name, filter));
                batches.insert(name, items);
            }
            Err(error) if scoped => {
                return Err(classify(&error, &name, surface, Scope::General));
            }
            Err(_) => {
                tracing::warn!(upstream = name, "catalogue unavailable");
                unavailable.push(name);
            }
        }
    }

    unavailable.sort();
    Ok(Collected {
        batches,
        unavailable,
    })
}

pub(super) async fn aggregate<T: Item>(
    targets: Targets,
    filter: &Filter,
    vault: &Vault,
    timeout: Duration,
    surface: Surface,
) -> Result<Vec<T>, ErrorData> {
    let collected = collect(targets, filter, vault, timeout, surface).await?;
    Ok(merge(collected.batches))
}

fn merge<T: Item>(batches: BTreeMap<String, Vec<T>>) -> Vec<T> {
    let mut merged = Vec::new();

    for (name, items) in batches {
        for mut item in items {
            if merged.len() >= MAX_ITEMS {
                tracing::warn!(
                    upstream = name,
                    "relay catalogue limit reached; items skipped"
                );
                break;
            }
            if !item.qualify(&name) {
                tracing::warn!(
                    upstream = name,
                    "catalogue item exceeds relay limits; skipped"
                );
                continue;
            }
            merged.push(item);
        }
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Tool {
        serde_json::from_value(serde_json::json!({"name": name, "inputSchema": {"type": "object"}}))
            .unwrap()
    }

    fn connections() -> Connections {
        ["one", "two"]
            .into_iter()
            .map(|name| {
                let upstream = crate::config::Upstream::Stdio {
                    command: "fixture".into(),
                    args: Vec::new(),
                    enabled: true,
                    disclosure: crate::config::UpstreamDisclosure::Inherit,
                };
                (name.to_owned(), Connection::new(upstream))
            })
            .collect()
    }

    fn scoped(value: serde_json::Value) -> RequestMetaObject {
        let mut meta = RequestMetaObject::new();
        meta.insert(UPSTREAM_SCOPE.to_owned(), value);
        meta
    }

    #[test]
    fn oversized_names_are_skipped_and_other_items_survive_in_upstream_order() {
        let batches = BTreeMap::from([
            ("two".to_owned(), vec![tool("b")]),
            (
                "one".to_owned(),
                vec![tool(&"x".repeat(MAX_NAME)), tool("a")],
            ),
        ]);

        let names: Vec<_> = merge(batches).into_iter().map(|tool| tool.name).collect();
        assert_eq!(names, ["one__a", "two__b"]);
    }

    #[test]
    fn the_item_cap_skips_the_excess_without_failing() {
        let batches = BTreeMap::from([
            ("one".to_owned(), vec![tool("a"); MAX_ITEMS]),
            ("two".to_owned(), vec![tool("b")]),
        ]);

        assert_eq!(merge(batches).len(), MAX_ITEMS);
    }

    #[test]
    fn scope_selects_one_upstream_and_rejects_unknown_ones() {
        let connections = connections();

        let all = targets(&connections, &RequestMetaObject::new()).unwrap();
        assert!(matches!(all, Targets::All(entries) if entries.len() == 2));

        let one = targets(&connections, &scoped(serde_json::json!("two"))).unwrap();
        assert!(matches!(one, Targets::One(target) if target.name == "two"));

        for value in [serde_json::json!("missing"), serde_json::json!(1)] {
            let error = targets(&connections, &scoped(value)).unwrap_err();
            assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert_eq!(error.data.unwrap()["relay"], "unknown_upstream");
        }
    }

    #[tokio::test]
    async fn targets_hold_in_flight_guards_until_dropped() {
        let connections = connections();
        let one = connections["one"].clone();
        let selected = targets(&connections, &RequestMetaObject::new()).unwrap();

        let retiring = one.clone();
        let retire = tokio::spawn(async move {
            retiring
                .retire(tokio_util::sync::CancellationToken::new())
                .await;
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!one.is_closed());

        drop(selected);
        tokio::time::timeout(Duration::from_millis(500), retire)
            .await
            .unwrap()
            .unwrap();
        assert!(one.is_closed());
    }
}
