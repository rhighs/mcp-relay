use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Request, State};
use axum::middleware::{self, Next};
use axum::response::Response;
use rmcp::ServerHandler;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

use super::Fixture;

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

#[derive(Clone, Debug)]
pub(crate) struct ObservedRequest {
    pub query: Option<String>,
    pub headers: BTreeMap<String, String>,
}

pub(crate) struct InspectingUpstream {
    endpoint: String,
    observed: Arc<Mutex<Vec<ObservedRequest>>>,
    server: tokio::task::JoinHandle<()>,
}

impl InspectingUpstream {
    pub(crate) async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("HTTP upstream port is available");
        let address = listener.local_addr().expect("listener has local address");
        let observed = Arc::new(Mutex::new(Vec::new()));

        let service = StreamableHttpService::new(
            || Ok(Fixture),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default().with_json_response(true),
        );
        let router = axum::Router::new().nest_service("/mcp", service).layer(
            middleware::from_fn_with_state(Arc::clone(&observed), capture),
        );

        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("inspecting HTTP upstream serves");
        });

        Self {
            endpoint: format!("http://{address}/mcp"),
            observed,
            server,
        }
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(crate) fn snapshot(&self) -> Vec<ObservedRequest> {
        self.observed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn clear(&self) {
        self.observed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

impl Drop for InspectingUpstream {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn capture(
    State(observed): State<Arc<Mutex<Vec<ObservedRequest>>>>,
    request: Request,
    next: Next,
) -> Response {
    let query = request.uri().query().map(str::to_owned);
    let mut headers = BTreeMap::new();
    for (name, value) in request.headers() {
        if let Ok(text) = value.to_str() {
            headers.insert(name.as_str().to_owned(), text.to_owned());
        }
    }
    observed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(ObservedRequest { query, headers });
    next.run(request).await
}
