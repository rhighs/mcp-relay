use rmcp::ServerHandler;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

pub(crate) struct HttpUpstream {
    endpoint: String,
    server: tokio::task::JoinHandle<()>,
}

impl HttpUpstream {
    pub(crate) async fn start<S, F>(factory: F) -> Self
    where
        S: ServerHandler + 'static,
        F: Fn() -> Result<S, std::io::Error> + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("HTTP upstream port is available");
        let address = listener
            .local_addr()
            .expect("HTTP upstream listener has a local address");

        let service = StreamableHttpService::new(
            factory,
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default().with_json_response(true),
        );
        let router = axum::Router::new().nest_service("/mcp", service);

        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("HTTP upstream serves");
        });

        Self {
            endpoint: format!("http://{address}/mcp"),
            server,
        }
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

impl Drop for HttpUpstream {
    fn drop(&mut self) {
        self.server.abort();
    }
}
