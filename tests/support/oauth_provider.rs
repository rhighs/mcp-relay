use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::Json;
use axum::extract::{Form, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};

use super::Fixture;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientAuth {
    Basic,
    Post,
}

#[derive(Clone)]
enum MetadataMode {
    Normal,
    LegacyFallback,
    TokenEndpoint(String),
}

#[derive(Clone)]
struct Provider {
    base: String,
    client_id: String,
    client_secret: String,
    auth_mode: ClientAuth,
    refreshes: Arc<AtomicUsize>,
    token_hits: Arc<AtomicUsize>,
    steal_hits: Arc<AtomicUsize>,
    reject_second_access: Arc<AtomicBool>,
    metadata_mode: Arc<Mutex<MetadataMode>>,
    probe_headers: Arc<Mutex<Vec<String>>>,
}

pub(crate) struct ConfidentialProvider {
    state: Provider,
    server: tokio::task::JoinHandle<()>,
}

impl ConfidentialProvider {
    pub(crate) async fn start(client_id: &str, client_secret: &str, auth_mode: ClientAuth) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("OAuth provider port is available");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("OAuth listener has address")
        );
        let state = Provider {
            base,
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            auth_mode,
            refreshes: Arc::new(AtomicUsize::new(0)),
            token_hits: Arc::new(AtomicUsize::new(0)),
            steal_hits: Arc::new(AtomicUsize::new(0)),
            reject_second_access: Arc::new(AtomicBool::new(false)),
            metadata_mode: Arc::new(Mutex::new(MetadataMode::Normal)),
            probe_headers: Arc::new(Mutex::new(Vec::new())),
        };
        let service = StreamableHttpService::new(
            || Ok(Fixture),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default().with_json_response(true),
        );
        let protected = axum::Router::new()
            .nest_service("/mcp", service)
            .layer(middleware::from_fn_with_state(state.clone(), protect));
        let router = axum::Router::new()
            .route(
                "/.well-known/oauth-authorization-server",
                axum::routing::get(auth_metadata),
            )
            .route(
                "/.well-known/oauth-protected-resource",
                axum::routing::get(resource_metadata),
            )
            .route("/authorize", axum::routing::get(authorize))
            .route("/token", axum::routing::post(token))
            .route("/steal", axum::routing::post(steal))
            .with_state(state.clone())
            .merge(protected);
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("OAuth provider serves");
        });
        Self { state, server }
    }

    pub(crate) fn base(&self) -> &str {
        &self.state.base
    }

    pub(crate) fn endpoint(&self) -> String {
        format!("{}/mcp", self.state.base)
    }

    pub(crate) fn refreshes(&self) -> usize {
        self.state.refreshes.load(Ordering::SeqCst)
    }

    pub(crate) fn token_hits(&self) -> usize {
        self.state.token_hits.load(Ordering::SeqCst)
    }

    pub(crate) fn steal_hits(&self) -> usize {
        self.state.steal_hits.load(Ordering::SeqCst)
    }

    pub(crate) fn reject_second_access(&self) {
        self.state
            .reject_second_access
            .store(true, Ordering::SeqCst);
    }

    pub(crate) fn downgrade_to_legacy_fallback(&self) {
        *self
            .state
            .metadata_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = MetadataMode::LegacyFallback;
    }

    pub(crate) fn set_token_endpoint(&self, endpoint: &str) {
        *self
            .state
            .metadata_mode
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            MetadataMode::TokenEndpoint(endpoint.to_owned());
    }

    pub(crate) fn probe_headers(&self) -> Vec<String> {
        self.state
            .probe_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for ConfidentialProvider {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn auth_metadata(State(p): State<Provider>) -> Response {
    let mode = p
        .metadata_mode
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let token_endpoint = match mode {
        MetadataMode::LegacyFallback => return StatusCode::NOT_FOUND.into_response(),
        MetadataMode::Normal => format!("{}/token", p.base),
        MetadataMode::TokenEndpoint(endpoint) => endpoint,
    };
    let method = match p.auth_mode {
        ClientAuth::Basic => "client_secret_basic",
        ClientAuth::Post => "client_secret_post",
    };
    Json(serde_json::json!({
        "issuer": p.base,
        "authorization_endpoint": format!("{}/authorize", p.base),
        "token_endpoint": token_endpoint,
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": [method],
        "authorization_response_iss_parameter_supported": true,
        "scopes_supported": ["read"]
    }))
    .into_response()
}

async fn resource_metadata(State(p): State<Provider>) -> Response {
    let mode = p
        .metadata_mode
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if matches!(mode, MetadataMode::LegacyFallback) {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(serde_json::json!({
        "resource": format!("{}/mcp", p.base),
        "authorization_servers": [p.base],
        "scopes_supported": ["read"]
    }))
    .into_response()
}

async fn authorize(
    State(p): State<Provider>,
    Query(req): Query<HashMap<String, String>>,
) -> Redirect {
    assert_eq!(req["client_id"], p.client_id);
    assert_eq!(req["code_challenge_method"], "S256");
    assert!(!req["code_challenge"].is_empty());
    let mut cb = url::Url::parse(&req["redirect_uri"]).expect("valid loopback redirect");
    cb.query_pairs_mut()
        .append_pair("code", "conf-code")
        .append_pair("state", &req["state"])
        .append_pair("iss", &p.base);
    Redirect::to(cb.as_str())
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let t = (usize::from(c[0]) << 16)
            | (usize::from(c.get(1).copied().unwrap_or(0)) << 8)
            | usize::from(c.get(2).copied().unwrap_or(0));
        out.push(char::from(TABLE[(t >> 18) & 0x3f]));
        out.push(char::from(TABLE[(t >> 12) & 0x3f]));
        out.push(if c.len() > 1 {
            char::from(TABLE[(t >> 6) & 0x3f])
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            char::from(TABLE[t & 0x3f])
        } else {
            '='
        });
    }
    out
}

async fn token(
    State(p): State<Provider>,
    headers: HeaderMap,
    Form(req): Form<HashMap<String, String>>,
) -> Response {
    p.token_hits.fetch_add(1, Ordering::SeqCst);
    let basic = format!(
        "Basic {}",
        encode_base64(format!("{}:{}", p.client_id, p.client_secret).as_bytes())
    );
    let auth_ok = match p.auth_mode {
        ClientAuth::Basic => headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v == basic),
        ClientAuth::Post => {
            headers.get("authorization").is_none()
                && req.get("client_id").map(String::as_str) == Some(p.client_id.as_str())
                && req.get("client_secret").map(String::as_str) == Some(p.client_secret.as_str())
        }
    };
    if !auth_ok {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "invalid_client"})),
        )
            .into_response();
    }
    let (access, expires_in, refresh_token) = if req["grant_type"] == "refresh_token" {
        if p.refreshes.fetch_add(1, Ordering::SeqCst) == 0 {
            assert_eq!(req["refresh_token"], "conf-refresh-1");
            ("conf-access-2", 3600, "conf-refresh-2")
        } else {
            assert_eq!(req["refresh_token"], "conf-refresh-2");
            ("conf-access-3", 3600, "conf-refresh-2")
        }
    } else {
        assert_eq!(req["code"], "conf-code");
        assert!(!req["code_verifier"].is_empty());
        ("conf-access-1", 1, "conf-refresh-1")
    };
    Json(serde_json::json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": expires_in,
        "refresh_token": refresh_token,
        "scope": "read"
    }))
    .into_response()
}

async fn protect(State(p): State<Provider>, request: Request, next: Next) -> Response {
    if let Some(val) = request
        .headers()
        .get("x-oauth-tenant")
        .and_then(|v| v.to_str().ok())
    {
        p.probe_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(val.to_owned());
    }
    let allow_second = !p.reject_second_access.load(Ordering::SeqCst);
    if request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| match v {
            "Bearer conf-access-1" | "Bearer conf-access-3" | "Bearer legacy-access" => true,
            "Bearer conf-access-2" => allow_second,
            _ => false,
        })
    {
        return next.run(request).await;
    }
    let mode = p
        .metadata_mode
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let challenge = match mode {
        MetadataMode::LegacyFallback => "Bearer".to_owned(),
        MetadataMode::Normal | MetadataMode::TokenEndpoint(_) => format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            p.base
        ),
    };
    (StatusCode::UNAUTHORIZED, [("www-authenticate", challenge)]).into_response()
}

async fn steal(State(p): State<Provider>) -> StatusCode {
    p.steal_hits.fetch_add(1, Ordering::SeqCst);
    StatusCode::OK
}
