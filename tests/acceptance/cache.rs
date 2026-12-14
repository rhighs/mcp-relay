use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use rmcp::model::{ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ErrorData, ServerHandler};

use crate::support::{Relay, fixture::Fixture};

#[derive(Clone)]
struct CachedUpstream(Arc<AtomicBool>);

impl ServerHandler for CachedUpstream {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if !self.0.load(Ordering::SeqCst) {
            return Err(ErrorData::internal_error("fixture unavailable", None));
        }
        Ok(Fixture
            .list_tools(request, context)
            .await?
            .with_ttl_ms(60_000))
    }
}

#[tokio::test]
async fn upstream_catalogue_failures_are_not_hidden_by_sdk_response_caching() {
    let online = Arc::new(AtomicBool::new(true));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let factory_flag = Arc::clone(&online);
    let service = StreamableHttpService::new(
        move || Ok(CachedUpstream(Arc::clone(&factory_flag))),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default().with_json_response(true),
    );
    let router = axum::Router::new().nest_service("/mcp", service);
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut relay = Relay::new().await;
    relay.add_http("cached", &format!("http://{address}/mcp"));
    relay.start().await;
    let client = relay.client().await;
    assert_eq!(client.list_all_tools().await.unwrap().len(), 8);
    online.store(false, Ordering::SeqCst);
    client.peer().clear_response_cache().await;
    assert!(
        client.list_all_tools().await.unwrap().is_empty(),
        "an unavailable upstream must not be presented as healthy through a cached catalogue"
    );
    client.cancel().await.unwrap();
    server.abort();
    let _ = server.await;
}
