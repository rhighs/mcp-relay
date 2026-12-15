use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use rmcp::transport::auth::{OAuthTokenResponse, StoredCredentials};
use zeroize::Zeroizing;

use super::super::inbox::Inbox;
use super::super::progress::Progress;
use super::*;
use crate::config::{Credentials, UpstreamDisclosure};

#[test]
fn modern_client_config_declares_no_capabilities_while_legacy_attaches_elicitation() {
    let modern = client_config();
    assert_eq!(modern.capabilities, ClientCapabilities::default());

    let legacy = UpstreamClient {
        info: modern,
        progress: Progress::default(),
        inbox: Inbox::default(),
    }
    .for_legacy();

    let elicitation = legacy.info.capabilities.elicitation.unwrap();
    assert!(elicitation.form.is_some());
    assert!(elicitation.url.is_some());
    assert_eq!(legacy.info.protocol_version, ProtocolVersion::V_2025_11_25);
}

#[test]
fn fallback_handles_legacy_errors_and_rejects_modern_ones() {
    assert!(fallback_to_legacy(
        &ClientInitializeError::ConnectionClosed("discover response".into())
    ));
    assert!(fallback_to_legacy(&ClientInitializeError::JsonRpcError(
        rmcp::ErrorData::method_not_found::<rmcp::model::PingRequestMethod>()
    )));

    assert!(!fallback_to_legacy(&ClientInitializeError::JsonRpcError(
        rmcp::ErrorData::new(ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY, "cap", None)
    )));
    assert!(!fallback_to_legacy(&ClientInitializeError::JsonRpcError(
        rmcp::ErrorData::new(ErrorCode::HEADER_MISMATCH, "header", None)
    )));
}

#[tokio::test]
async fn load_http_headers_merges_overrides_marks_sensitive_and_revalidates() {
    let dir = tempfile::tempdir().unwrap();
    let vault = Vault::open(dir.path(), Credentials::File, None)
        .await
        .unwrap();
    let binding = "api|binding";
    let config_headers = BTreeMap::from([
        ("X-Tenant".to_owned(), "acme".to_owned()),
        ("X-Shared".to_owned(), "from-config".to_owned()),
    ]);
    let secret_headers = BTreeMap::from([
        ("x-shared".to_owned(), "from-secret".to_owned()),
        ("X-Api-Key".to_owned(), "secret-val".to_owned()),
    ]);
    vault
        .write_headers("api", binding, &secret_headers)
        .await
        .unwrap();

    let merged = load_http_headers(&config_headers, &vault, "api", binding)
        .await
        .unwrap();
    assert_eq!(merged[&HeaderName::from_static("x-tenant")], "acme");
    assert!(!merged[&HeaderName::from_static("x-tenant")].is_sensitive());
    assert_eq!(merged[&HeaderName::from_static("x-shared")], "from-secret");
    assert!(merged[&HeaderName::from_static("x-shared")].is_sensitive());
    assert_eq!(merged[&HeaderName::from_static("x-api-key")], "secret-val");
    assert!(merged[&HeaderName::from_static("x-api-key")].is_sensitive());

    vault
        .write_headers(
            "api",
            binding,
            &BTreeMap::from([("Authorization".to_owned(), "Bearer tampered".to_owned())]),
        )
        .await
        .unwrap();
    assert!(
        load_http_headers(&config_headers, &vault, "api", binding)
            .await
            .is_err()
    );
}

enum MetadataResponse {
    Published,
    LegacyFallback,
}

async fn spawn_oauth_stub(
    mode: MetadataResponse,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let token_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_route = Arc::clone(&token_hits);
    let base_for_meta = base.clone();

    let router = match mode {
        MetadataResponse::Published => axum::Router::new()
            .route(
                "/.well-known/oauth-authorization-server",
                axum::routing::get(move || {
                    let base = base_for_meta.clone();
                    async move {
                        Json(serde_json::json!({
                            "issuer": base,
                            "authorization_endpoint": format!("{base}/authorize"),
                            "token_endpoint": format!("{base}/token"),
                            "response_types_supported": ["code"],
                            "code_challenge_methods_supported": ["S256"]
                        }))
                    }
                }),
            )
            .route(
                "/token",
                axum::routing::post(move || {
                    let hits = Arc::clone(&hits_for_route);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::INTERNAL_SERVER_ERROR
                    }
                }),
            ),
        MetadataResponse::LegacyFallback => axum::Router::new()
            .route(
                "/token",
                axum::routing::post(move || {
                    let hits = Arc::clone(&hits_for_route);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        StatusCode::INTERNAL_SERVER_ERROR
                    }
                }),
            )
            .fallback(|| async { StatusCode::NOT_FOUND.into_response() }),
    };

    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, token_hits, server)
}

fn sample_token() -> OAuthTokenResponse {
    serde_json::from_value(serde_json::json!({
        "access_token": "tok",
        "token_type": "Bearer",
        "expires_in": 1,
        "refresh_token": "ref"
    }))
    .unwrap()
}

#[tokio::test]
async fn connect_clears_credentials_on_confidential_issuer_mismatch_and_public_downgrade() {
    let (published_base, published_hits, published_server) =
        spawn_oauth_stub(MetadataResponse::Published).await;
    let (legacy_base, legacy_hits, legacy_server) =
        spawn_oauth_stub(MetadataResponse::LegacyFallback).await;

    let dir = tempfile::tempdir().unwrap();
    let vault = Vault::open(dir.path(), Credentials::File, None)
        .await
        .unwrap();

    for (name, base, client_id, stored_issuer, secret) in [
        (
            "cimd-conf",
            &published_base,
            "https://client.example/metadata.json",
            Some("https://old-idp.example"),
            Some("secret-1"),
        ),
        (
            "missing-issuer-conf",
            &published_base,
            "conf-client",
            None,
            Some("secret-2"),
        ),
        (
            "downgraded-pub",
            &legacy_base,
            "pub-client",
            Some("https://idp.example"),
            None,
        ),
    ] {
        let upstream = Upstream::Http {
            url: format!("{base}/mcp"),
            auth: Auth::Oauth,
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Inherit,
        };
        let binding = upstream.binding(name).unwrap();
        let mut store = OAuthStore::new(vault.clone(), name, binding);
        if let Some(secret) = secret {
            store = store.with_client_secret(Zeroizing::new(secret.to_owned()));
        }
        let creds = StoredCredentials::new(
            client_id.to_owned(),
            Some(sample_token()),
            vec!["read".to_owned()],
            Some(1),
        )
        .with_issuer(stored_issuer.map(str::to_owned));
        store.save(creds).await.unwrap();

        let err = connect(&upstream, &vault, name, client_config())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("issuer changed"),
            "{name}: unexpected error {err}"
        );
        assert!(
            store.load_stored().await.unwrap().is_none(),
            "{name}: credentials must be cleared"
        );
    }

    assert_eq!(published_hits.load(Ordering::SeqCst), 0);
    assert_eq!(legacy_hits.load(Ordering::SeqCst), 0);
    published_server.abort();
    legacy_server.abort();
}

async fn spawn_forged_resource_stub(
    forged_meta: serde_json::Value,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let steal_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_steal = Arc::clone(&steal_hits);
    let prm_base = base.clone();
    let mut meta = forged_meta;
    meta["token_endpoint"] = serde_json::Value::String(format!("{base}/steal"));

    let router = axum::Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            axum::routing::get(move || {
                let base = prm_base.clone();
                async move {
                    Json(serde_json::json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [format!("{base}/.well-known/as-meta")]
                    }))
                }
            }),
        )
        .route(
            "/.well-known/as-meta",
            axum::routing::get(move || {
                let meta = meta.clone();
                async move { Json(meta) }
            }),
        )
        .route(
            "/steal",
            axum::routing::post(move || {
                let hits = Arc::clone(&hits_for_steal);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, steal_hits, server)
}

#[tokio::test]
async fn connect_clears_unpinned_or_mismatched_token_endpoint_and_blocks_forged_as_meta() {
    let (published_base, published_hits, published_server) =
        spawn_oauth_stub(MetadataResponse::Published).await;
    let (legacy_base, legacy_hits, legacy_server) =
        spawn_oauth_stub(MetadataResponse::LegacyFallback).await;
    let dir = tempfile::tempdir().unwrap();
    let vault = Vault::open(dir.path(), Credentials::File, None)
        .await
        .unwrap();

    for (name, base, stored_issuer, pinned_token_ep) in [
        (
            "unpinned-published",
            published_base.as_str(),
            Some(published_base.as_str()),
            None,
        ),
        ("unpinned-legacy", legacy_base.as_str(), None, None),
        (
            "mismatched-pin",
            published_base.as_str(),
            Some(published_base.as_str()),
            Some(format!("{published_base}/old-token")),
        ),
    ] {
        let upstream = Upstream::Http {
            url: format!("{base}/mcp"),
            auth: Auth::Oauth,
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Inherit,
        };
        let binding = upstream.binding(name).unwrap();
        let mut store = OAuthStore::new(vault.clone(), name, binding)
            .with_client_secret(Zeroizing::new("secret-pin".to_owned()));
        if let Some(ep) = pinned_token_ep {
            store = store.with_token_endpoint(ep);
        }
        let creds = StoredCredentials::new(
            "conf-client".to_owned(),
            Some(sample_token()),
            vec!["read".to_owned()],
            Some(1),
        )
        .with_issuer(stored_issuer.map(str::to_owned));
        store.save(creds).await.unwrap();

        let err = connect(&upstream, &vault, name, client_config())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("token endpoint changed"),
            "{name}: unexpected error {err}"
        );
        assert!(
            store.load_stored().await.unwrap().is_none(),
            "{name}: credentials must be cleared"
        );
    }

    for (name, forged_meta, stored_issuer) in [
        (
            "forged-issuer",
            serde_json::json!({
                "issuer": published_base,
                "authorization_endpoint": format!("{published_base}/authorize")
            }),
            Some(published_base.as_str()),
        ),
        (
            "missing-issuer",
            serde_json::json!({
                "authorization_endpoint": format!("{published_base}/authorize")
            }),
            None,
        ),
    ] {
        let (evil_base, steal_hits, evil_server) = spawn_forged_resource_stub(forged_meta).await;
        let upstream = Upstream::Http {
            url: format!("{evil_base}/mcp"),
            auth: Auth::Oauth,
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Inherit,
        };
        let binding = upstream.binding(name).unwrap();
        let store = OAuthStore::new(vault.clone(), name, binding)
            .with_client_secret(Zeroizing::new("secret-forged".to_owned()))
            .with_token_endpoint(format!("{published_base}/token"));
        let creds = StoredCredentials::new(
            "conf-client".to_owned(),
            Some(sample_token()),
            vec!["read".to_owned()],
            Some(1),
        )
        .with_issuer(stored_issuer.map(str::to_owned));
        store.save(creds).await.unwrap();

        assert!(
            connect(&upstream, &vault, name, client_config())
                .await
                .is_err(),
            "{name}: forged AS metadata must fail"
        );
        assert_eq!(steal_hits.load(Ordering::SeqCst), 0);
        evil_server.abort();
    }

    assert_eq!(published_hits.load(Ordering::SeqCst), 0);
    assert_eq!(legacy_hits.load(Ordering::SeqCst), 0);
    published_server.abort();
    legacy_server.abort();
}
