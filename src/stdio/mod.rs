mod scope;

use std::future::Future;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResponse, CallToolResult,
    CancelledNotificationParam, ClientConfig, ClientRequest, CompleteRequest,
    CompleteRequestParams, CompleteResult, GetPromptRequest, GetPromptRequestParams,
    GetPromptResponse, Implementation, ListPromptsRequest, ListPromptsResult,
    ListResourceTemplatesRequest, ListResourceTemplatesResult, ListResourcesRequest,
    ListResourcesResult, ListToolsRequest, ListToolsResult, PaginatedRequestParams,
    ProgressNotificationParam, ProgressToken, ProtocolVersion, ReadResourceRequest,
    ReadResourceRequestParams, ReadResourceResponse, RequestId, ServerCapabilities, ServerConfig,
    ServerResult,
};
use rmcp::service::{
    NotificationContext, Peer, PeerRequestOptions, RequestContext, RoleClient, RoleServer,
    RunningService,
};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, ClientServiceExt, ErrorData, ServerHandler, ServiceError, ServiceExt};

use scope::{Mode, Surface, Target};

use crate::config::Config;
use crate::upstream::{CONNECT_TIMEOUT, Progress, Subscription, client_config, lifecycle};
use crate::vault::Vault;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) async fn run(
    home: &Path,
    key_file: Option<&Path>,
    server: Option<String>,
) -> Result<()> {
    let config = Config::load(home).await?;
    let mode = match server {
        None => Mode::Aggregated,
        Some(name) => {
            let Some(upstream) = config.upstreams.get(&name) else {
                bail!("unknown server {name}; run mcp-relay list to see configured servers");
            };
            if !upstream.is_enabled() {
                bail!(
                    "server {name} is disabled; enable it with mcp-relay config set upstreams.{name}.enabled true"
                );
            }
            Mode::Server(name)
        }
    };

    let vault = Vault::open(home, config.credentials, key_file).await?;
    let token = crate::relay::access_token(&vault).await?;
    let token_str = std::str::from_utf8(&token).context("relay access token is not UTF-8")?;

    let progress = Progress::default();
    let client =
        connect_daemon(crate::relay::endpoint(&config), token_str, progress.clone()).await?;
    drop(token);

    client
        .peer()
        .set_response_cache_config(rmcp::ClientCacheConfig::disabled())
        .await;

    let instructions = match &mode {
        Mode::Aggregated => client
            .peer_info()
            .and_then(|info| info.instructions.clone()),
        Mode::Server(_) => None,
    };
    let bridge = Bridge {
        peer: client.peer().clone(),
        progress,
        mode,
        instructions,
    };

    let served = match bridge.serve(rmcp::transport::stdio()).await {
        Ok(service) => service
            .waiting()
            .await
            .map(|_| ())
            .context("stdio MCP session failed"),
        Err(error) => Err(error).context("serve MCP over stdio"),
    };
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, client.cancel()).await;
    served
}

#[derive(Debug, Clone)]
struct BridgeClient {
    info: ClientConfig,
    progress: Progress,
}

impl ClientHandler for BridgeClient {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress.dispatch(params);
    }
}

async fn connect_daemon(
    endpoint: String,
    token: &str,
    progress: Progress,
) -> Result<RunningService<RoleClient, BridgeClient>> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .context("build HTTP client")?;
    let transport = StreamableHttpClientTransport::with_client(
        http,
        StreamableHttpClientTransportConfig::with_uri(endpoint).auth_header(token),
    );
    let handler = BridgeClient {
        info: client_config(),
        progress,
    };

    tokio::time::timeout(
        CONNECT_TIMEOUT,
        handler.serve_with_lifecycle(transport, lifecycle()),
    )
    .await
    .context("timed out connecting to relay daemon")?
    .context("relay unavailable; run mcp-relay serve or mcp-relay service install")
}

#[derive(Debug, Clone)]
struct Bridge {
    peer: Peer<RoleClient>,
    progress: Progress,
    mode: Mode,
    instructions: Option<String>,
}

impl Bridge {
    async fn forward(
        &self,
        context: &RequestContext<RoleServer>,
        target: Target,
        request: ClientRequest,
    ) -> Result<ServerResult, ErrorData> {
        let request = self.mode.wrap_request(request)?;
        let meta = scope::request_meta(&context.meta, &self.mode, Surface::of(context), target);
        let response = async {
            let handle = self
                .peer
                .send_request_with_option(request, PeerRequestOptions::no_options().with_meta(meta))
                .await?;
            let mut abandon = Abandon::new(self.peer.clone(), handle.id.clone());
            let subscription = context.meta.get_progress_token().map(|token| {
                (
                    token,
                    self.progress.subscribe(handle.progress_token.clone()),
                )
            });

            let response = handle.await_response();
            let result = match subscription {
                None => response.await,
                Some((token, mut subscription)) => {
                    pump(context, token, &mut subscription, response).await
                }
            };
            abandon.disarm();
            result
        };

        tokio::select! {
            () = context.ct.cancelled() => Err(relay_error("cancelled", "request cancelled")),
            result = response => result
                .map(|res| self.mode.unwrap_result(res))
                .map_err(|error| self.map_error(error)),
        }
    }

    fn map_error(&self, error: ServiceError) -> ErrorData {
        match error {
            ServiceError::McpError(error) => self.mode.unwrap_error(error),
            ServiceError::Timeout { .. } => {
                relay_error("timeout", "relay request timed out; call was not retried")
            }
            ServiceError::Cancelled { .. } => relay_error("cancelled", "request cancelled"),
            ServiceError::TransportClosed | ServiceError::TransportSend(_) => relay_error(
                "unavailable",
                "relay connection closed; run mcp-relay status",
            ),
            _ => unexpected_response(),
        }
    }
}

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        let config = ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .enable_completions()
                .build(),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
        .with_server_info(Implementation::new("mcp-relay", env!("CARGO_PKG_VERSION")));

        match &self.instructions {
            Some(instructions) => config.with_instructions(instructions.clone()),
            None => config,
        }
    }

    async fn list_tools(
        &self,
        params: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let req = ListToolsRequest {
            params,
            ..Default::default()
        }
        .into();
        match self.forward(&context, Target::Scoped, req).await? {
            ServerResult::ListToolsResult(res) => Ok(res),
            _ => Err(unexpected_response()),
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let req = CallToolRequest::new(request).into();
        match self.forward(&context, Target::Scoped, req).await? {
            ServerResult::CallToolResult(res) => Ok(CallToolResponse::Complete(res)),
            ServerResult::InputRequiredResult(res) => Ok(CallToolResponse::InputRequired(res)),
            ServerResult::EmptyResult(_) => Ok(CallToolResponse::Complete(
                CallToolResult::success(Vec::new()),
            )),
            _ => Err(unexpected_response()),
        }
    }

    async fn list_prompts(
        &self,
        params: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let req = ListPromptsRequest {
            params,
            ..Default::default()
        }
        .into();
        match self.forward(&context, Target::Scoped, req).await? {
            ServerResult::ListPromptsResult(res) => Ok(res),
            _ => Err(unexpected_response()),
        }
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let req = GetPromptRequest::new(request).into();
        match self.forward(&context, Target::Direct, req).await? {
            ServerResult::GetPromptResult(res) => Ok(GetPromptResponse::Complete(res)),
            ServerResult::InputRequiredResult(res) => Ok(GetPromptResponse::InputRequired(res)),
            _ => Err(unexpected_response()),
        }
    }

    async fn list_resources(
        &self,
        params: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let req = ListResourcesRequest {
            params,
            ..Default::default()
        }
        .into();
        match self.forward(&context, Target::Scoped, req).await? {
            ServerResult::ListResourcesResult(res) => Ok(res),
            _ => Err(unexpected_response()),
        }
    }

    async fn list_resource_templates(
        &self,
        params: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let req = ListResourceTemplatesRequest {
            params,
            ..Default::default()
        }
        .into();
        match self.forward(&context, Target::Scoped, req).await? {
            ServerResult::ListResourceTemplatesResult(res) => Ok(res),
            _ => Err(unexpected_response()),
        }
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let req = ReadResourceRequest::new(request).into();
        match self.forward(&context, Target::Direct, req).await? {
            ServerResult::ReadResourceResult(res) => Ok(ReadResourceResponse::Complete(res)),
            ServerResult::InputRequiredResult(res) => Ok(ReadResourceResponse::InputRequired(res)),
            _ => Err(unexpected_response()),
        }
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        let req = CompleteRequest::new(request).into();
        match self.forward(&context, Target::Direct, req).await? {
            ServerResult::CompleteResult(res) => Ok(res),
            _ => Err(unexpected_response()),
        }
    }
}

fn relay_error(tag: &'static str, message: &'static str) -> ErrorData {
    ErrorData::internal_error(message, Some(serde_json::json!({"relay": tag})))
}

fn unexpected_response() -> ErrorData {
    relay_error("unavailable", "unexpected relay response")
}

async fn pump(
    context: &RequestContext<RoleServer>,
    token: ProgressToken,
    subscription: &mut Subscription,
    response: impl Future<Output = Result<ServerResult, ServiceError>>,
) -> Result<ServerResult, ServiceError> {
    tokio::pin!(response);
    let mut last = None;

    loop {
        tokio::select! {
            biased;
            Some(update) = subscription.receiver.recv() => {
                if update.progress.is_finite() && last.is_none_or(|prev| update.progress > prev) {
                    last = Some(update.progress);
                    let mut params = ProgressNotificationParam::new(token.clone(), update.progress);
                    params.total = update.total;
                    params.message = update.message;
                    let _ = context.peer.notify_progress(params).await;
                }
            }
            result = &mut response => return result,
        }
    }
}

#[must_use]
#[derive(Debug)]
struct Abandon {
    peer: Peer<RoleClient>,
    id: Option<RequestId>,
}

impl Abandon {
    fn new(peer: Peer<RoleClient>, id: RequestId) -> Self {
        Self { peer, id: Some(id) }
    }

    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for Abandon {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let peer = self.peer.clone();
        runtime.spawn(async move {
            let reason = Some("request cancelled by stdio client".to_owned());
            let _ = peer
                .notify_cancelled(CancelledNotificationParam::new(Some(id), reason))
                .await;
        });
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<BridgeClient>();
    assert_send_sync::<Bridge>();
};
