use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rmcp::ErrorData;
use rmcp::model::{Prompt, RequestMetaObject, Resource, ResourceTemplate, Tool};
use rmcp::service::{Peer, RoleClient};

use super::Surface;
use super::failure::{Relay, Scope, classify};
use crate::naming::{MAX_NAME, prefixed, resource_uri, template_uri};
use crate::upstream::{Connection, Connections};
use crate::vault::Vault;

const SCOPE: &str = "dev.mcp-relay/upstream";

const MAX_ITEMS: usize = 10_000;

const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) trait Item: Sized + Send + 'static {
    fn fetch(peer: Peer<RoleClient>) -> impl Future<Output = Result<Vec<Self>>> + Send;

    fn qualify(&mut self, upstream: &str) -> bool;
}

impl Item for Tool {
    async fn fetch(peer: Peer<RoleClient>) -> Result<Vec<Self>> {
        crate::catalogue::tools(&peer).await
    }

    fn qualify(&mut self, upstream: &str) -> bool {
        self.name = prefixed(upstream, &self.name).into();
        self.name.len() <= MAX_NAME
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
pub(crate) struct Targets {
    connections: Vec<(String, Arc<Connection>)>,
    scoped: bool,
}

pub(crate) fn targets(
    connections: &Connections,
    meta: &RequestMetaObject,
) -> Result<Targets, ErrorData> {
    let Some(scope) = meta.get(SCOPE) else {
        return Ok(Targets {
            connections: connections
                .iter()
                .map(|(name, connection)| (name.clone(), Arc::clone(connection)))
                .collect(),
            scoped: false,
        });
    };
    let (name, connection) = scope
        .as_str()
        .and_then(|name| connections.get_key_value(name))
        .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))?;
    Ok(Targets {
        connections: vec![(name.clone(), Arc::clone(connection))],
        scoped: true,
    })
}

pub(crate) async fn aggregate<T: Item>(
    targets: Targets,
    vault: &Vault,
    timeout: Duration,
    surface: Surface,
) -> Result<Vec<T>, ErrorData> {
    let limit = timeout.min(UPSTREAM_TIMEOUT);
    let mut fetches = tokio::task::JoinSet::new();
    for (name, connection) in targets.connections {
        let vault = vault.clone();
        fetches.spawn(async move {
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
    while let Some(joined) = fetches.join_next().await {
        let (name, fetched) = joined
            .map_err(|_| Relay::Unavailable.error("upstream unavailable; run mcp-relay doctor"))?;
        match fetched {
            Ok(items) => {
                batches.insert(name, items);
            }
            Err(error) if targets.scoped => {
                return Err(classify(&error, &name, surface, Scope::General));
            }
            Err(_) => tracing::warn!(upstream = name, "catalogue unavailable"),
        }
    }
    Ok(merge(batches))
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
                };
                (name.to_owned(), Arc::new(Connection::new(upstream)))
            })
            .collect()
    }

    fn scoped(value: serde_json::Value) -> RequestMetaObject {
        let mut meta = RequestMetaObject::new();
        meta.insert(SCOPE.to_owned(), value);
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
        assert!(!all.scoped);
        assert_eq!(all.connections.len(), 2);
        let one = targets(&connections, &scoped(serde_json::json!("two"))).unwrap();
        assert!(one.scoped);
        assert_eq!(one.connections[0].0, "two");
        for value in [serde_json::json!("missing"), serde_json::json!(1)] {
            let error = targets(&connections, &scoped(value)).unwrap_err();
            assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert_eq!(error.data.unwrap()["relay"], "unknown_upstream");
        }
    }
}
