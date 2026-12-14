use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use axum::Json;
use axum::extract::{Form, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use tokio::io::AsyncBufReadExt;

use crate::support::{Relay, fixture::Fixture};

#[derive(Clone)]
struct Provider {
    base: String,
    refreshes: Arc<AtomicUsize>,
}

async fn authorization_metadata(State(provider): State<Provider>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "issuer": provider.base,
        "authorization_endpoint": format!("{}/authorize", provider.base),
        "token_endpoint": format!("{}/token", provider.base),
        "registration_endpoint": format!("{}/register", provider.base),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "authorization_response_iss_parameter_supported": true,
        "scopes_supported": ["read"]
    }))
}

async fn resource_metadata(State(provider): State<Provider>) -> Json<serde_json::Value> {
    Json(
        serde_json::json!({"resource":format!("{}/mcp",provider.base), "authorization_servers":[provider.base], "scopes_supported":["read"]}),
    )
}

async fn registration(
    Json(request): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    assert_eq!(request["token_endpoint_auth_method"], "none");
    (
        StatusCode::CREATED,
        Json(
            serde_json::json!({"client_id":"fixture-client", "redirect_uris":request["redirect_uris"], "token_endpoint_auth_method":"none"}),
        ),
    )
}

async fn authorize(
    State(provider): State<Provider>,
    Query(request): Query<HashMap<String, String>>,
) -> Redirect {
    assert_eq!(request["code_challenge_method"], "S256");
    assert!(!request["code_challenge"].is_empty());
    let mut callback =
        url::Url::parse(&request["redirect_uri"]).expect("SDK supplies a valid loopback redirect");
    callback
        .query_pairs_mut()
        .append_pair("code", "fixture-code")
        .append_pair("state", &request["state"])
        .append_pair("iss", &provider.base);
    Redirect::to(callback.as_str())
}

async fn token(
    State(provider): State<Provider>,
    Form(request): Form<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let access = if request["grant_type"] == "refresh_token" {
        assert_eq!(request["refresh_token"], "fixture-refresh");
        provider.refreshes.fetch_add(1, Ordering::SeqCst);
        "fixture-access-refreshed"
    } else {
        assert_eq!(request["code"], "fixture-code");
        assert!(!request["code_verifier"].is_empty());
        "fixture-access"
    };
    Json(
        serde_json::json!({"access_token":access, "token_type":"Bearer", "expires_in":if access.ends_with("refreshed") {3600} else {1}, "refresh_token":"fixture-refresh", "scope":"read"}),
    )
}

async fn protect(State(provider): State<Provider>, request: Request, next: Next) -> Response {
    if request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value == "Bearer fixture-access" || value == "Bearer fixture-access-refreshed"
        })
    {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(
            "www-authenticate",
            format!(
                "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
                provider.base
            ),
        )],
    )
        .into_response()
}

#[tokio::test]
async fn oauth_pkce_rejects_wrong_state_persists_encrypted_and_refreshes_after_restart() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = Provider {
        base: format!("http://{}", listener.local_addr().unwrap()),
        refreshes: Arc::new(AtomicUsize::new(0)),
    };
    let service = StreamableHttpService::new(
        || Ok(Fixture),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default().with_json_response(true),
    );
    let protected = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(provider.clone(), protect));
    let router = axum::Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            axum::routing::get(authorization_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            axum::routing::get(resource_metadata),
        )
        .route("/register", axum::routing::post(registration))
        .route("/authorize", axum::routing::get(authorize))
        .route("/token", axum::routing::post(token))
        .with_state(provider.clone())
        .merge(protected);
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "oauth",
        "--url",
        &format!("{}/mcp", provider.base),
        "--auth",
        "oauth",
    ]);
    let mut command = tokio::process::Command::from(relay.command());
    let mut child = command
        .args(["auth", "login", "oauth"])
        .env("BROWSER", browser())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let authorization_url = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.starts_with("http://") {
                return Some(line);
            }
        }
        None
    })
    .await
    .unwrap();
    let Some(authorization_url) = authorization_url else {
        let output = child.wait_with_output().await.unwrap();
        panic!(
            "OAuth setup failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let authorization = url::Url::parse(&authorization_url).unwrap();
    let query: HashMap<_, _> = authorization.query_pairs().into_owned().collect();
    let redirect = &query["redirect_uri"];
    let wrong = format!(
        "{redirect}?code=fixture-code&state=invalid&iss={}",
        provider.base
    );
    assert_eq!(
        reqwest::get(wrong).await.unwrap().status(),
        400,
        "CSRF state must be validated before token exchange"
    );
    let response = reqwest::get(&authorization_url).await.unwrap();
    assert_eq!(
        response.status(),
        200,
        "valid browser authorization must reach the callback"
    );
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "OAuth login failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let encrypted = std::fs::read(relay.directory.path().join("vault/oauth.enc")).unwrap();
    assert!(!String::from_utf8_lossy(&encrypted).contains("fixture-refresh"));
    tokio::time::sleep(Duration::from_secs(2)).await;
    relay.start().await;
    let client = relay.client().await;
    assert_eq!(client.list_all_tools().await.unwrap().len(), 8);
    assert!(
        provider.refreshes.load(Ordering::SeqCst) >= 1,
        "expired credentials must refresh from the encrypted vault"
    );
    client.cancel().await.unwrap();
    relay.stop();
    relay.start().await;
    let client = relay.client().await;
    assert_eq!(
        client.list_all_tools().await.unwrap().len(),
        8,
        "refreshed credentials must persist across daemon restart"
    );
    client.cancel().await.unwrap();
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn oauth_login_rejects_non_http_authorization_endpoint_before_spawning_browser() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let meta_base = base.clone();
    let res_base = base.clone();
    let router = axum::Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            axum::routing::get(move || {
                let base = meta_base.clone();
                async move {
                    Json(serde_json::json!({
                        "issuer": base,
                        "authorization_endpoint": "file://attacker.example/share/x",
                        "token_endpoint": format!("{base}/token"),
                        "registration_endpoint": format!("{base}/register"),
                        "response_types_supported": ["code"],
                        "grant_types_supported": ["authorization_code"],
                        "code_challenge_methods_supported": ["S256"],
                        "token_endpoint_auth_methods_supported": ["none"]
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            axum::routing::get(move || {
                let base = res_base.clone();
                async move {
                    Json(serde_json::json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [base]
                    }))
                }
            }),
        )
        .route("/register", axum::routing::post(registration))
        .route(
            "/mcp",
            axum::routing::post({
                let base = base.clone();
                move || {
                    let base = base.clone();
                    async move {
                        (
                            StatusCode::UNAUTHORIZED,
                            [(
                                "www-authenticate",
                                format!(
                                    "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\""
                                ),
                            )],
                        )
                    }
                }
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let relay = Relay::new().await;
    relay.success(&[
        "add",
        "evil",
        "--url",
        &format!("{base}/mcp"),
        "--auth",
        "oauth",
    ]);
    let browser_log = relay.directory.path().join("browser.log");
    let output = tokio::process::Command::from(relay.command())
        .args(["auth", "login", "evil"])
        .env("BROWSER", Relay::fixture_path())
        .env("MCP_RELAY_TEST_LOG", &browser_log)
        .output()
        .await
        .unwrap();
    assert!(
        !output.status.success(),
        "file:// authorization URL must fail"
    );
    assert!(
        !browser_log.exists(),
        "browser must not be spawned for rejected authorization URL"
    );
    server.abort();
    let _ = server.await;
}

fn browser() -> std::path::PathBuf {
    if cfg!(windows) {
        std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot is set"))
            .join("System32")
            .join("whoami.exe")
    } else {
        "/usr/bin/true".into()
    }
}
