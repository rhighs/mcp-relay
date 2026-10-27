use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, GetPromptRequestParams, GetPromptResponse,
    Implementation, ListPromptsResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::upstream::{Connection, Connections};

#[derive(Debug, Clone)]
pub(crate) struct Gateway {
    vault: crate::vault::Vault,
    connections: Arc<Connections>,
    permits: Arc<Semaphore>,
    timeout: Duration,
}

impl Gateway {
    pub(crate) fn new(config: &Config, vault: crate::vault::Vault) -> Self {
        let connections = config
            .upstreams
            .iter()
            .map(|(name, upstream)| (name.clone(), Arc::new(Connection::new(upstream.clone()))))
            .collect();
        Self {
            vault,
            connections: Arc::new(connections),
            permits: Arc::new(Semaphore::new(config.concurrency)),
            timeout: Duration::from_secs(config.timeout_seconds),
        }
    }

    async fn bounded<T>(
        &self,
        context: &RequestContext<RoleServer>,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T, ErrorData> {
        let _permit = self
            .permits
            .try_acquire()
            .map_err(|_| ErrorData::internal_error("relay is busy; retry later", None))?;
        tokio::select! {
            () = context.ct.cancelled() => Err(ErrorData::internal_error("request cancelled", None)),
            result = tokio::time::timeout(self.timeout, operation) => {
                result.map_err(|_| ErrorData::internal_error("upstream request timed out; call was not retried", None))?
                    .map_err(|_error| { tracing::warn!("upstream request failed; run mcp-relay doctor"); ErrorData::internal_error("upstream unavailable; run mcp-relay doctor", None) })
            }
        }
    }

    fn route(&self, name: &str) -> Result<(&str, &Arc<Connection>, String), ErrorData> {
        let (upstream, item) = split_name(name)?;
        let (name, connection) = self
            .connections
            .get_key_value(upstream)
            .ok_or_else(|| ErrorData::invalid_params("unknown upstream", None))?;
        Ok((name, connection, item.to_owned()))
    }

    pub(crate) async fn close(&self) {
        let mut closing = tokio::task::JoinSet::new();
        for connection in self.connections.values() {
            let connection = Arc::clone(connection);
            closing.spawn(async move { connection.close().await });
        }
        while closing.join_next().await.is_some() {}
    }
}

fn split_name(name: &str) -> Result<(&str, &str), ErrorData> {
    let (upstream, item) = name
        .split_once("__")
        .filter(|(_, item)| !item.is_empty())
        .ok_or_else(|| ErrorData::invalid_params("expected upstream__name", None))?;
    crate::config::valid_name(upstream)
        .map_err(|_| ErrorData::invalid_params("invalid upstream name", None))?;
    Ok((upstream, item))
}

fn resource_uri(upstream: &str, uri: &str) -> String {
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("uri", uri)
        .finish();
    format!("mcp-relay://{upstream}/?{query}")
}

fn parse_resource(uri: &str) -> Result<(String, String), ErrorData> {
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
    let pairs: Vec<_> = parsed.query_pairs().collect();
    if pairs.len() != 1 || pairs[0].0 != "uri" {
        return Err(ErrorData::invalid_params("resource URI missing", None));
    }
    Ok((host.to_owned(), pairs[0].1.to_string()))
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_prompts().enable_resources().build())
            .with_protocol_version(rmcp::model::ProtocolVersion::V_2026_07_28)
            .with_server_info(Implementation::new("mcp-relay", env!("CARGO_PKG_VERSION")))
            .with_instructions("Tools and prompts are named upstream__name. Sampling, elicitation, tasks, subscriptions, completion and resource templates are not exposed by this relay.")
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        reject_cursor(request)?;
        self.bounded(&context, async {
            let mut tools = Vec::new();
            for (name, connection) in self.connections.iter() {
                let result = tokio::time::timeout(Duration::from_secs(15), async {
                    let peer = connection.peer(&self.vault, name).await?;
                    crate::catalogue::tools(&peer).await
                })
                .await;
                match result {
                    Ok(Ok(upstream_tools)) => {
                        for mut tool in upstream_tools {
                            let prefixed = format!("{name}__{}", tool.name);
                            if prefixed.len() > 128 || tools.len() >= 10_000 {
                                anyhow::bail!("upstream tool catalogue exceeds relay limits");
                            }
                            tool.name = prefixed.into();
                            tools.push(tool);
                        }
                    }
                    _ => tracing::warn!(upstream = name, "tool catalogue unavailable"),
                }
            }
            Ok(ListToolsResult {
                tools,
                ..Default::default()
            })
        })
        .await
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let (name, connection, original) = self.route(&request.name)?;
        request.name = original.into();
        self.bounded(&context, async {
            let peer = connection.peer(&self.vault, name).await?;
            Ok(peer.call_tool(request).await?.into())
        })
        .await
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        reject_cursor(request)?;
        self.bounded(&context, async {
            let mut prompts = Vec::new();
            for (name, connection) in self.connections.iter() {
                let result = tokio::time::timeout(Duration::from_secs(15), async {
                    let peer = connection.peer(&self.vault, name).await?;
                    crate::catalogue::prompts(&peer).await
                })
                .await;
                match result {
                    Ok(Ok(items)) => {
                        for mut prompt in items {
                            if prompts.len() >= 10_000 {
                                anyhow::bail!("relay catalogue limit exceeded");
                            }
                            prompt.name = format!("{name}__{}", prompt.name);
                            prompts.push(prompt);
                        }
                    }
                    _ => tracing::warn!(upstream = name, "prompt catalogue unavailable"),
                }
            }
            Ok(ListPromptsResult {
                prompts,
                ..Default::default()
            })
        })
        .await
    }

    async fn get_prompt(
        &self,
        mut request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let (name, connection, original) = self.route(&request.name)?;
        request.name = original;
        self.bounded(&context, async {
            Ok(connection
                .peer(&self.vault, name)
                .await?
                .get_prompt(request)
                .await?
                .into())
        })
        .await
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        reject_cursor(request)?;
        self.bounded(&context, async {
            let mut resources = Vec::new();
            for (name, connection) in self.connections.iter() {
                let result = tokio::time::timeout(Duration::from_secs(15), async {
                    let peer = connection.peer(&self.vault, name).await?;
                    crate::catalogue::resources(&peer).await
                })
                .await;
                match result {
                    Ok(Ok(items)) => {
                        for mut resource in items {
                            if resources.len() >= 10_000 {
                                anyhow::bail!("relay catalogue limit exceeded");
                            }
                            resource.uri = resource_uri(name, &resource.uri);
                            resources.push(resource);
                        }
                    }
                    _ => tracing::warn!(upstream = name, "resource catalogue unavailable"),
                }
            }
            Ok(ListResourcesResult {
                resources,
                ..Default::default()
            })
        })
        .await
    }

    async fn read_resource(
        &self,
        mut request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let (name, original) = parse_resource(&request.uri)?;
        let connection = self
            .connections
            .get(&name)
            .ok_or_else(|| ErrorData::invalid_params("unknown resource upstream", None))?;
        request.uri = original;
        self.bounded(&context, async {
            let mut result = connection
                .peer(&self.vault, &name)
                .await?
                .read_resource(request)
                .await?;
            for content in &mut result.contents {
                match content {
                    rmcp::model::ResourceContents::TextResourceContents { uri, .. }
                    | rmcp::model::ResourceContents::BlobResourceContents { uri, .. } => {
                        *uri = resource_uri(&name, uri)
                    }
                    _ => anyhow::bail!("unknown resource content type"),
                }
            }
            Ok(result.into())
        })
        .await
    }
}

fn reject_cursor(request: Option<PaginatedRequestParams>) -> Result<(), ErrorData> {
    if request.is_some_and(|request| request.cursor.is_some()) {
        return Err(ErrorData::invalid_params(
            "relay catalogues are not paginated",
            None,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::{any, proptest};

    proptest! {
        #[test]
        fn arbitrary_resource_uris_round_trip(uri in ".{0,2048}") {
            let wrapped = resource_uri("upstream-1", &uri);
            let parsed = parse_resource(&wrapped).unwrap();
            proptest::prop_assert_eq!(parsed, ("upstream-1".to_owned(), uri));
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
}
