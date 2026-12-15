use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResponse, ClientRequest, CompleteRequest,
    CompleteRequestParams, CompleteResult, GetPromptRequest, GetPromptRequestParams,
    GetPromptResponse, Implementation, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
    ReadResourceRequest, ReadResourceRequestParams, ReadResourceResponse, Reference,
    RequestMetaObject, ResultType, ServerCapabilities, ServerConfig, ServerResult,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceError};
use tokio::sync::Semaphore;

use super::aggregate::{self, Item};
use super::failure::{self, Relay, Scope};
use super::forward;
use super::legacy;
use super::parked::{Key, Parked};
use super::progressive::{self, MetaTool};
use super::response;
use super::surface::Surface;
use crate::config::{Config, Disclosure, ProgressiveConfig};
use crate::naming::{UPSTREAM_SCOPE, parse_resource, prefixed, resource_uri, split_name};
use crate::upstream::{Connection, Connections};
use crate::vault::Vault;

const INSTRUCTIONS: &str = "Tools and prompts are named upstream__name. Resources are wrapped as mcp-relay://upstream/?uri=<uri> and resource templates as mcp-relay://upstream/raw/<template>. Set _meta \"dev.mcp-relay/upstream\" on a list request to list one upstream. Upstream input requests reach clients only as input_required results; tasks and subscriptions are not exposed by this relay.";

struct Route<'a> {
    name: &'a str,
    connection: &'a Connection,
    item: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Gateway {
    vault: Vault,
    connections: Arc<Connections>,
    permits: Arc<Semaphore>,
    parked: Parked,
    timeout: Duration,
    disclosure: Disclosure,
    progressive: ProgressiveConfig,
}

impl Gateway {
    pub(crate) fn new(config: &Config, vault: Vault) -> Self {
        let connections = config
            .upstreams
            .iter()
            .filter(|(_, upstream)| upstream.is_enabled())
            .map(|(name, upstream)| (name.clone(), Connection::new(upstream.clone())))
            .collect();
        let timeout = Duration::from_secs(config.timeout_seconds);

        Self {
            vault,
            connections: Arc::new(connections),
            permits: Arc::new(Semaphore::new(config.concurrency)),
            parked: Parked::new(config.concurrency, timeout),
            timeout,
            disclosure: config.disclosure,
            progressive: config.progressive.clone(),
        }
    }

    fn progressive_active(&self) -> bool {
        progressive::is_active(self.disclosure, &self.connections)
    }

    pub(crate) async fn close(&self) {
        self.parked.clear();

        let mut closing = tokio::task::JoinSet::new();
        for connection in self.connections.values() {
            let connection = connection.clone();
            closing.spawn(async move { connection.close().await });
        }

        while closing.join_next().await.is_some() {}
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
        let surface = Surface::of(context);

        self.admit(context, async {
            tokio::time::timeout(self.timeout, operation)
                .await
                .map_err(|_| {
                    Relay::Timeout.error("upstream request timed out; call was not retried")
                })?
                .map_err(|error| failure::classify(&error, upstream, surface, Scope::General))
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
        let surface = Surface::of(context);

        self.admit(
            context,
            aggregate::aggregate(targets, &self.vault, self.timeout, surface),
        )
        .await
    }

    fn upstream(&self, name: &str) -> Result<(&str, &Connection), ErrorData> {
        self.connections
            .get_key_value(name)
            .map(|(name, connection)| (name.as_str(), connection))
            .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))
    }

    fn route(&self, name: &str) -> Result<Route<'_>, ErrorData> {
        let (upstream, item) = split_name(name)?;
        let (name, connection) = self.upstream(upstream)?;

        Ok(Route {
            name,
            connection,
            item: item.to_owned(),
        })
    }

    async fn forward_interactive<T>(
        &self,
        context: &RequestContext<RoleServer>,
        name: &str,
        connection: &Connection,
        key: Key,
        request: ClientRequest,
        map: fn(ServerResult, &RequestMetaObject, Surface, &str) -> Result<T>,
    ) -> Result<T, ErrorData> {
        let surface = Surface::of(context);
        let scope = match key {
            Key::Resource(_) => Scope::ReadResource,
            Key::Tool(_) | Key::Prompt(_) => Scope::General,
        };
        let classify = |error: &anyhow::Error| failure::classify(error, name, surface, scope);

        self.admit(context, async {
            let deadline = tokio::time::Instant::now() + self.timeout;
            let peer = tokio::time::timeout_at(deadline, connection.peer(&self.vault, name))
                .await
                .map_err(|_| {
                    Relay::Timeout.error("upstream request timed out; call was not retried")
                })?
                .map_err(|error| classify(&error))?;

            if !forward::modern(&peer)
                && let Some((state, responses)) = legacy::relay_resume(&request)
            {
                let result = self
                    .parked
                    .resume(&state, key, responses, &context.meta, surface)
                    .await
                    .map_err(|error| classify(&error))?;
                return map(result, &context.meta, surface, name).map_err(|error| classify(&error));
            }

            tokio::time::timeout_at(deadline, async {
                let result =
                    forward::send(&peer, connection, &self.parked, Some(key), context, request)
                        .await?;
                map(result, &context.meta, surface, name)
            })
            .await
            .map_err(|_| Relay::Timeout.error("upstream request timed out; call was not retried"))?
            .map_err(|error| classify(&error))
        })
        .await
    }
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        let instructions = if self.progressive_active() {
            progressive::instructions(&self.progressive)
        } else {
            INSTRUCTIONS.to_owned()
        };

        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .enable_completions()
                .build(),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
        .with_server_info(Implementation::new("mcp-relay", env!("CARGO_PKG_VERSION")))
        .with_instructions(instructions)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = if self.progressive_active() && !context.meta.contains_key(UPSTREAM_SCOPE) {
            reject_cursor(request)?;
            let fut = progressive::list_tools(
                self.disclosure,
                &self.progressive,
                &self.connections,
                &self.vault,
                self.timeout,
                Surface::of(&context),
            );
            self.admit(&context, fut).await?
        } else {
            self.catalogue(request, &context).await?
        };

        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let active = self.progressive_active();
        let (name, connection, key) = if active
            && let Some(meta) = progressive::resolve_meta_tool(&self.progressive, &request.name)
        {
            if meta != MetaTool::Execute {
                let fut = progressive::dispatch_discovery(
                    meta,
                    &request,
                    &self.progressive,
                    &self.connections,
                    &self.vault,
                    self.timeout,
                    Surface::of(&context),
                );
                return self.admit(&context, fut).await;
            }
            let (server, forwarded) = progressive::prepare_execute(request)?;
            let (name, connection) = self.upstream(&server)?;
            let key = Key::Tool(prefixed(name, &forwarded.name));
            request = forwarded;
            (name, connection, key)
        } else {
            let key = Key::Tool(request.name.to_string());
            let route = self.route(&request.name)?;
            if active {
                progressive::check_direct_call(
                    self.disclosure,
                    &self.progressive,
                    route.connection,
                    &context.meta,
                    &request.name,
                )?;
            }
            request.name = route.item.into();
            (route.name, route.connection, key)
        };

        self.forward_interactive(
            &context,
            name,
            connection,
            key,
            CallToolRequest::new(request).into(),
            response::tool,
        )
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
        let key = Key::Prompt(request.name.clone());
        let route = self.route(&request.name)?;
        request.name = route.item;

        self.forward_interactive(
            &context,
            route.name,
            route.connection,
            key,
            GetPromptRequest::new(request).into(),
            response::prompt,
        )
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
        let key = Key::Resource(resource_uri(name, &original));
        request.uri = original;

        self.forward_interactive(
            &context,
            name,
            connection,
            key,
            ReadResourceRequest::new(request).into(),
            response::resource,
        )
        .await
    }

    async fn complete(
        &self,
        mut request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        let (name, connection) = match &mut request.r#ref {
            Reference::Prompt(prompt) => {
                let route = self.route(&prompt.name)?;
                prompt.name = route.item;
                (route.name, route.connection)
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
                let mut result = CompleteResult::default();
                result.result_type = Some(ResultType::COMPLETE);
                return Ok(result);
            }

            let request = CompleteRequest::new(request).into();
            match forward::send(&peer, connection, &self.parked, None, &context, request).await? {
                ServerResult::CompleteResult(mut result) => {
                    result.result_type.get_or_insert(ResultType::COMPLETE);
                    Ok(result)
                }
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

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    fn assert_future_send<F: Future + Send>(_: F) {}

    assert_send_sync::<Gateway>();
    let _ = |gateway: &Gateway| assert_future_send(gateway.close());
};
