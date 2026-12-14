use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use rmcp::model::{ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};

use crate::support::{Fixture, HttpUpstream, Relay};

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
    let factory_flag = Arc::clone(&online);
    let upstream = HttpUpstream::start(move || Ok(CachedUpstream(Arc::clone(&factory_flag)))).await;

    let mut relay = Relay::new().await;
    relay.add_http("cached", upstream.endpoint());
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
}
