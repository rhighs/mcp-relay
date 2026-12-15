use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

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
use super::parked::Key;
use super::progressive::{self, MetaTool};
use super::response;
use super::state::{AcquiredUpstream, Snapshot, State};
use super::surface::Surface;
use crate::config::Config;
use crate::naming::{UPSTREAM_SCOPE, parse_resource, prefixed, resource_uri};
use crate::vault::Vault;

const INSTRUCTIONS: &str = "Tools and prompts are named upstream__name. Resources are wrapped as mcp-relay://upstream/?uri=<uri> and resource templates as mcp-relay://upstream/raw/<template>. Set _meta \"dev.mcp-relay/upstream\" on a list request to list one upstream. Upstream input requests reach clients only as input_required results; tasks and subscriptions are not exposed by this relay.";

#[derive(Debug, Clone)]
pub(crate) struct Gateway {
    vault: Vault,
    state: State,
}

impl Gateway {
    pub(crate) fn new(config: &Config, vault: Vault) -> Self {
        Self {
            vault,
            state: State::new(config),
        }
    }

    pub(crate) fn reconcile(&self, config: &Config, invalidated: &BTreeSet<String>) {
        self.state.reconcile(config, invalidated);
    }

    pub(crate) async fn close(&self) {
        self.state.close().await;
    }

    #[cfg(test)]
    pub(crate) fn connection(&self, name: &str) -> Option<crate::upstream::Connection> {
        self.state.snapshot().connections.get(name).cloned()
    }

    #[cfg(test)]
    pub(crate) fn disclosure(&self) -> crate::config::Disclosure {
        self.state.snapshot().disclosure
    }

    async fn admit<T>(
        permits: &Semaphore,
        context: &RequestContext<RoleServer>,
        operation: impl Future<Output = Result<T, ErrorData>>,
    ) -> Result<T, ErrorData> {
        let _permit = permits
            .try_acquire()
            .map_err(|_| Relay::Busy.error("relay is busy; retry later"))?;

        tokio::select! {
            () = context.ct.cancelled() => Err(Relay::Cancelled.error("request cancelled")),
            result = operation => result,
        }
    }

    async fn bounded<T>(
        snapshot: &Snapshot,
        context: &RequestContext<RoleServer>,
        upstream: &str,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T, ErrorData> {
        let surface = Surface::of(context);

        Self::admit(&snapshot.permits, context, async {
            tokio::time::timeout(snapshot.timeout, operation)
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
        snapshot: &Snapshot,
        request: Option<PaginatedRequestParams>,
        context: &RequestContext<RoleServer>,
    ) -> Result<Vec<T>, ErrorData> {
        reject_cursor(request)?;

        let targets = aggregate::targets(&snapshot.connections, &context.meta)?;
        let surface = Surface::of(context);

        Self::admit(
            &snapshot.permits,
            context,
            aggregate::aggregate(targets, &self.vault, snapshot.timeout, surface),
        )
        .await
    }

    async fn forward_interactive<T>(
        &self,
        context: &RequestContext<RoleServer>,
        target: AcquiredUpstream,
        key: Key,
        request: ClientRequest,
        map: fn(ServerResult, &RequestMetaObject, Surface, &str) -> Result<T>,
    ) -> Result<T, ErrorData> {
        let surface = Surface::of(context);
        let scope = match key {
            Key::Resource(_) => Scope::ReadResource,
            Key::Tool(_) | Key::Prompt(_) => Scope::General,
        };
        let classify =
            |error: &anyhow::Error| failure::classify(error, &target.name, surface, scope);

        Self::admit(&target.snapshot.permits, context, async {
            let deadline = tokio::time::Instant::now() + target.snapshot.timeout;
            let peer = tokio::time::timeout_at(
                deadline,
                target.connection.peer(&self.vault, &target.name),
            )
            .await
            .map_err(|_| Relay::Timeout.error("upstream request timed out; call was not retried"))?
            .map_err(|error| classify(&error))?;

            if !forward::modern(&peer)
                && let Some((state, responses)) = legacy::relay_resume(&request)
            {
                let result = self
                    .state
                    .parked()
                    .resume(&state, key, responses, &context.meta, surface)
                    .await
                    .map_err(|error| classify(&error))?;
                return map(result, &context.meta, surface, &target.name)
                    .map_err(|error| classify(&error));
            }

            tokio::time::timeout_at(deadline, async {
                let result = forward::send(
                    &peer,
                    &target.connection,
                    self.state.parked(),
                    Some(key),
                    context,
                    request,
                )
                .await?;
                map(result, &context.meta, surface, &target.name)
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
        let snapshot = self.state.snapshot();
        let instructions = if snapshot.progressive_active() {
            progressive::instructions(&snapshot.progressive)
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
        let snapshot = self.state.snapshot();
        let tools = if snapshot.progressive_active() && !context.meta.contains_key(UPSTREAM_SCOPE) {
            reject_cursor(request)?;
            let fut = progressive::list_tools(
                snapshot.disclosure,
                &snapshot.progressive,
                &snapshot.connections,
                &self.vault,
                snapshot.timeout,
                Surface::of(&context),
            );
            Self::admit(&snapshot.permits, &context, fut).await?
        } else {
            self.catalogue(&snapshot, request, &context).await?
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
        let snapshot = self.state.snapshot();
        let (target, key) = if snapshot.progressive_active()
            && let Some(meta) = progressive::resolve_meta_tool(&snapshot.progressive, &request.name)
        {
            if meta != MetaTool::Execute {
                let fut = progressive::dispatch_discovery(
                    meta,
                    &request,
                    &snapshot.progressive,
                    &snapshot.connections,
                    &self.vault,
                    snapshot.timeout,
                    Surface::of(&context),
                );
                return Self::admit(&snapshot.permits, &context, fut).await;
            }
            let (server, forwarded) = progressive::prepare_execute(request)?;
            let target = self.state.acquire_upstream(&server)?;
            let key = Key::Tool(prefixed(&target.name, &forwarded.name));
            request = forwarded;
            (target, key)
        } else {
            let key = Key::Tool(request.name.to_string());
            let route = self.state.acquire_route(&request.name)?;
            if route.upstream.snapshot.progressive_active() {
                progressive::check_direct_call(
                    route.upstream.snapshot.disclosure,
                    &route.upstream.snapshot.progressive,
                    &route.upstream.connection,
                    &context.meta,
                    &request.name,
                )?;
            }
            request.name = route.item.into();
            (route.upstream, key)
        };

        self.forward_interactive(
            &context,
            target,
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
        let snapshot = self.state.snapshot();
        Ok(ListPromptsResult {
            prompts: self.catalogue(&snapshot, request, &context).await?,
            ..Default::default()
        })
    }

    async fn get_prompt(
        &self,
        mut request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let key = Key::Prompt(request.name.clone());
        let route = self.state.acquire_route(&request.name)?;
        request.name = route.item;

        self.forward_interactive(
            &context,
            route.upstream,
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
        let snapshot = self.state.snapshot();
        Ok(ListResourcesResult {
            resources: self.catalogue(&snapshot, request, &context).await?,
            ..Default::default()
        })
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let snapshot = self.state.snapshot();
        Ok(ListResourceTemplatesResult {
            resource_templates: self.catalogue(&snapshot, request, &context).await?,
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        mut request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let (upstream, original) = parse_resource(&request.uri)?;
        let target = self.state.acquire_upstream(&upstream)?;
        let key = Key::Resource(resource_uri(&target.name, &original));
        request.uri = original;

        self.forward_interactive(
            &context,
            target,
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
        let target = match &mut request.r#ref {
            Reference::Prompt(prompt) => {
                let route = self.state.acquire_route(&prompt.name)?;
                prompt.name = route.item;
                route.upstream
            }
            Reference::Resource(template) => {
                let (upstream, original) = parse_resource(&template.uri)?;
                template.uri = original;
                self.state.acquire_upstream(&upstream)?
            }
            _ => return Err(Relay::Unsupported.error("unsupported completion reference")),
        };

        let snapshot = Arc::clone(&target.snapshot);
        Self::bounded(&snapshot, &context, &target.name, async {
            let peer = target.connection.peer(&self.vault, &target.name).await?;
            if peer
                .peer_info()
                .is_none_or(|info| info.capabilities.completions.is_none())
            {
                let mut result = CompleteResult::default();
                result.result_type = Some(ResultType::COMPLETE);
                return Ok(result);
            }

            let request = CompleteRequest::new(request).into();
            match forward::send(
                &peer,
                &target.connection,
                self.state.parked(),
                None,
                &context,
                request,
            )
            .await?
            {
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
