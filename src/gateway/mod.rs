mod aggregate;
mod failure;
mod forward;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResponse, CompleteRequest,
    CompleteRequestParams, CompleteResult, GetPromptRequest, GetPromptRequestParams,
    GetPromptResponse, Implementation, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ReadResourceRequest,
    ReadResourceRequestParams, ReadResourceResponse, Reference, ServerCapabilities, ServerConfig,
    ServerResult,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceError};
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::naming::{parse_resource, split_name};
use crate::upstream::{Connection, Connections};
use aggregate::Item;
use failure::Relay;

const INSTRUCTIONS: &str = "Tools and prompts are named upstream__name. Resources are wrapped as mcp-relay://upstream/?uri=<uri> and resource templates as mcp-relay://upstream/raw/<template>. Set _meta \"dev.mcp-relay/upstream\" on a list request to list one upstream. Upstream input requests reach clients only as input_required results; tasks and subscriptions are not exposed by this relay.";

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

    async fn admit<T>(
        &self,
        context: &RequestContext<RoleServer>,
        operation: impl Future<Output = Result<T, ErrorData>>,
    ) -> Result<T, ErrorData> {
        let _permit = self
            .permits
            .try_acquire()
            .map_err(|_| Relay::Busy.error("relay is busy; retry later"))?;
        tokio::select! {
            () = context.ct.cancelled() => Err(Relay::Cancelled.error("request cancelled")),
            result = operation => result,
        }
    }

    async fn bounded<T>(
        &self,
        context: &RequestContext<RoleServer>,
        upstream: &str,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T, ErrorData> {
        self.admit(context, async {
            tokio::time::timeout(self.timeout, operation)
                .await
                .map_err(|_| {
                    Relay::Timeout.error("upstream request timed out; call was not retried")
                })?
                .map_err(|error| failure::classify(&error, upstream))
        })
        .await
    }

    async fn catalogue<T: Item>(
        &self,
        request: Option<PaginatedRequestParams>,
        context: &RequestContext<RoleServer>,
    ) -> Result<Vec<T>, ErrorData> {
        reject_cursor(request)?;
        let targets = aggregate::targets(&self.connections, &context.meta)?;
        self.admit(
            context,
            aggregate::aggregate(targets, &self.vault, self.timeout),
        )
        .await
    }

    fn upstream(&self, name: &str) -> Result<(&str, &Arc<Connection>), ErrorData> {
        self.connections
            .get_key_value(name)
            .map(|(name, connection)| (name.as_str(), connection))
            .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))
    }

    fn route(&self, name: &str) -> Result<(&str, &Arc<Connection>, String), ErrorData> {
        let (upstream, item) = split_name(name)?;
        let (name, connection) = self.upstream(upstream)?;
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

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .enable_completions()
                .build(),
        )
        .with_protocol_version(rmcp::model::ProtocolVersion::V_2026_07_28)
        .with_server_info(Implementation::new("mcp-relay", env!("CARGO_PKG_VERSION")))
        .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult {
            tools: self.catalogue(request, &context).await?,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let (name, connection, original) = self.route(&request.name)?;
        request.name = original.into();
        self.bounded(&context, name, async {
            let peer = connection.peer(&self.vault, name).await?;
            let request = CallToolRequest::new(request).into();
            let result = forward::send(&peer, connection.progress(), &context, request).await?;
            forward::tool(result, &context.meta, name)
        })
        .await
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(ListPromptsResult {
            prompts: self.catalogue(request, &context).await?,
            ..Default::default()
        })
    }

    async fn get_prompt(
        &self,
        mut request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let (name, connection, original) = self.route(&request.name)?;
        request.name = original;
        self.bounded(&context, name, async {
            let peer = connection.peer(&self.vault, name).await?;
            let request = GetPromptRequest::new(request).into();
            let result = forward::send(&peer, connection.progress(), &context, request).await?;
            forward::prompt(result, &context.meta, name)
        })
        .await
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult {
            resources: self.catalogue(request, &context).await?,
            ..Default::default()
        })
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(ListResourceTemplatesResult {
            resource_templates: self.catalogue(request, &context).await?,
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        mut request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let (upstream, original) = parse_resource(&request.uri)?;
        let (name, connection) = self.upstream(&upstream)?;
        request.uri = original;
        self.bounded(&context, name, async {
            let peer = connection.peer(&self.vault, name).await?;
            let request = ReadResourceRequest::new(request).into();
            let result = forward::send(&peer, connection.progress(), &context, request).await?;
            forward::resource(result, &context.meta, name)
        })
        .await
    }

    async fn complete(
        &self,
        mut request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        let (name, connection) = match &mut request.r#ref {
            Reference::Prompt(prompt) => {
                let (name, connection, original) = self.route(&prompt.name)?;
                prompt.name = original;
                (name, connection)
            }
            Reference::Resource(template) => {
                let (upstream, original) = parse_resource(&template.uri)?;
                template.uri = original;
                self.upstream(&upstream)?
            }
            _ => return Err(Relay::Unsupported.error("unsupported completion reference")),
        };
        self.bounded(&context, name, async {
            let peer = connection.peer(&self.vault, name).await?;
            if peer
                .peer_info()
                .is_none_or(|info| info.capabilities.completions.is_none())
            {
                return Ok(CompleteResult::default());
            }
            let request = CompleteRequest::new(request).into();
            match forward::send(&peer, connection.progress(), &context, request).await? {
                ServerResult::CompleteResult(result) => Ok(result),
                _ => Err(ServiceError::UnexpectedResponse.into()),
            }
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
