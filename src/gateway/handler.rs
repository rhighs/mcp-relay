use std::sync::Arc;

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResponse, CompleteRequest,
    CompleteRequestParams, CompleteResult, GetPromptRequest, GetPromptRequestParams,
    GetPromptResponse, Implementation, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
    ReadResourceRequest, ReadResourceRequestParams, ReadResourceResponse, Reference, ResultType,
    ServerCapabilities, ServerConfig, ServerResult,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceError};

use super::aggregate;
use super::failure::Relay;
use super::forward;
use super::gateway::Gateway;
use super::parked::Key;
use super::profile::Selection;
use super::progressive;
use super::response;
use super::state::{CallPlan, ToolList};
use super::surface::Surface;
use crate::naming::{parse_resource, resource_uri};

const INSTRUCTIONS: &str = "Tools and prompts are named upstream__name. Resources are wrapped as mcp-relay://upstream/?uri=<uri> and resource templates as mcp-relay://upstream/raw/<template>. Set _meta \"dev.mcp-relay/upstream\" on a list request to list one upstream. Upstream input requests reach clients only as input_required results; tasks and subscriptions are not exposed by this relay.";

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
        reject_cursor(request)?;
        let selection = Selection::of(&context);
        let (snapshot, filter, plan) = self.state.acquire_tool_list(&context.meta, &selection)?;
        let surface = Surface::of(&context);
        let tools = match plan {
            ToolList::Progressive(entries) => {
                let fut =
                    progressive::list_tools(&snapshot, entries, &filter, &self.vault, surface);
                Self::admit(&snapshot.permits, &context, fut).await?
            }
            ToolList::Catalogue(targets) => {
                let fut =
                    aggregate::aggregate(targets, &filter, &self.vault, snapshot.timeout, surface);
                Self::admit(&snapshot.permits, &context, fut).await?
            }
        };

        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match self
            .state
            .acquire_tool_call(request, &context.meta, &Selection::of(&context))?
        {
            CallPlan::Discovery(snapshot, discovery) => {
                let fut = progressive::dispatch_discovery(
                    discovery,
                    &snapshot,
                    &self.vault,
                    Surface::of(&context),
                );
                Self::admit(&snapshot.permits, &context, fut).await
            }
            CallPlan::Forward(target, key, request) => {
                self.forward_interactive(
                    &context,
                    target,
                    key,
                    CallToolRequest::new(request).into(),
                    response::tool,
                )
                .await
            }
        }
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
        let route = self
            .state
            .acquire_route(&request.name, &Selection::of(&context))?;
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
        let target = self
            .state
            .acquire_upstream(&upstream, &Selection::of(&context))?;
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
                let route = self
                    .state
                    .acquire_route(&prompt.name, &Selection::of(&context))?;
                prompt.name = route.item;
                route.upstream
            }
            Reference::Resource(template) => {
                let (upstream, original) = parse_resource(&template.uri)?;
                template.uri = original;
                self.state
                    .acquire_upstream(&upstream, &Selection::of(&context))?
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

pub(super) fn reject_cursor(request: Option<PaginatedRequestParams>) -> Result<(), ErrorData> {
    if request.is_some_and(|request| request.cursor.is_some()) {
        return Err(ErrorData::invalid_params(
            "relay catalogues are not paginated",
            None,
        ));
    }

    Ok(())
}
