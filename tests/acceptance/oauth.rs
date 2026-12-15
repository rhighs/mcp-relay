use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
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

use crate::support::{Fixture, Relay, rpc_error, text_of, tool_call};

#[derive(Clone)]
struct Provider {
    base: String,
    authorization_endpoint: Option<String>,
    refreshes: Arc<AtomicUsize>,
}

struct ProviderServer {
    base: String,
    refreshes: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl Provider {
    async fn start(authorization_endpoint: Option<&str>) -> ProviderServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("OAuth provider port is available");
        let base = format!(
            "http://{}",
            listener
                .local_addr()
                .expect("OAuth provider listener has an address")
        );
        let refreshes = Arc::new(AtomicUsize::new(0));
        let provider = Self {
            base: base.clone(),
            authorization_endpoint: authorization_endpoint.map(str::to_owned),
            refreshes: Arc::clone(&refreshes),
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
            .with_state(provider)
            .merge(protected);

        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("OAuth provider serves");
        });

        ProviderServer {
            base,
            refreshes,
            server,
        }
    }
}

impl Drop for ProviderServer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn authorization_metadata(State(provider): State<Provider>) -> Json<serde_json::Value> {
    let authorization_endpoint = provider
        .authorization_endpoint
        .unwrap_or_else(|| format!("{}/authorize", provider.base));

    Json(serde_json::json!({
        "issuer": provider.base,
        "authorization_endpoint": authorization_endpoint,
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
    Json(serde_json::json!({
        "resource": format!("{}/mcp", provider.base),
        "authorization_servers": [provider.base],
        "scopes_supported": ["read"]
    }))
}

async fn registration(
    Json(request): Json<serde_json::Value>,
) -> (StatusCode, Json<serde_json::Value>) {
    assert_eq!(request["token_endpoint_auth_method"], "none");

    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "client_id": "fixture-client",
            "redirect_uris": request["redirect_uris"],
            "token_endpoint_auth_method": "none"
        })),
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

    let expires_in = if access.ends_with("refreshed") {
        3600
    } else {
        1
    };

    Json(serde_json::json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": expires_in,
        "refresh_token": "fixture-refresh",
        "scope": "read"
    }))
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

fn browser() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot is set"))
            .join("System32")
            .join("whoami.exe")
    } else {
        "/usr/bin/true".into()
    }
}

enum CsrfProbe {
    Skip,
    Verify,
}

async fn run_oauth_login(relay: &Relay, provider_base: &str, name: &str, probe: CsrfProbe) {
    let mut command = tokio::process::Command::from(relay.command());
    let mut child = command
        .args(["auth", "login", name])
        .env("BROWSER", browser())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn auth login");

    let mut lines = tokio::io::BufReader::new(child.stdout.take().expect("stdout")).lines();
    let authorization_url = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.expect("read line") {
            if line.starts_with("http://") {
                return Some(line);
            }
        }
        None
    })
    .await
    .expect("auth url timeout");
    let Some(authorization_url) = authorization_url else {
        let output = child.wait_with_output().await.expect("wait output");
        panic!(
            "OAuth setup failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };

    if matches!(probe, CsrfProbe::Verify) {
        let authorization = url::Url::parse(&authorization_url).expect("parse auth url");
        let query: HashMap<_, _> = authorization.query_pairs().into_owned().collect();
        let redirect = &query["redirect_uri"];
        let wrong = format!("{redirect}?code=fixture-code&state=invalid&iss={provider_base}");
        assert_eq!(
            reqwest::get(wrong).await.expect("csrf request").status(),
            400,
            "CSRF state must be validated before token exchange"
        );
    }

    let response = reqwest::get(&authorization_url)
        .await
        .expect("auth callback");
    assert_eq!(
        response.status(),
        200,
        "valid browser authorization must reach the callback"
    );

    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("login exit timeout")
        .expect("login output");
    assert!(
        output.status.success(),
        "OAuth login failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn oauth_pkce_rejects_wrong_state_persists_encrypted_and_refreshes_after_restart() {
    let provider = Provider::start(None).await;

    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "oauth",
        "--url",
        &format!("{}/mcp", provider.base),
        "--auth",
        "oauth",
    ]);

    run_oauth_login(&relay, &provider.base, "oauth", CsrfProbe::Verify).await;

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
}

#[tokio::test]
async fn oauth_live_login_auto_refresh_and_logout_hot_reload_without_restart() {
    let provider = Provider::start(None).await;

    let mut relay = Relay::new().await;
    relay.success(&[
        "add",
        "oauth",
        "--url",
        &format!("{}/mcp", provider.base),
        "--auth",
        "oauth",
    ]);
    relay.start().await;

    let client = relay.uncached_client().await;
    let missing = rpc_error(
        client
            .call_tool(tool_call("oauth__echo", serde_json::json!({"text": "pre"})))
            .await,
    );
    assert_eq!(missing.data.unwrap()["relay"], "unavailable");

    run_oauth_login(&relay, &provider.base, "oauth", CsrfProbe::Skip).await;

    let logged_in = client
        .call_tool(tool_call("oauth__echo", serde_json::json!({"text": "ok"})))
        .await
        .unwrap();
    assert_eq!(text_of(&logged_in), "ok");

    tokio::time::sleep(Duration::from_secs(2)).await;
    let refreshed = client
        .call_tool(tool_call(
            "oauth__echo",
            serde_json::json!({"text": "refreshed"}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&refreshed), "refreshed");
    assert!(
        provider.refreshes.load(Ordering::SeqCst) >= 1,
        "live OAuth session must auto-refresh without restart"
    );

    let after_refresh = client
        .call_tool(tool_call(
            "oauth__echo",
            serde_json::json!({"text": "still-live"}),
        ))
        .await
        .unwrap();
    assert_eq!(text_of(&after_refresh), "still-live");

    relay.success(&["auth", "logout", "oauth"]);
    let revoked = rpc_error(
        client
            .call_tool(tool_call("oauth__echo", serde_json::json!({"text": "bye"})))
            .await,
    );
    assert_eq!(
        revoked.data.unwrap()["relay"],
        "unavailable",
        "OAuth logout must immediately revoke the live upstream session without restart"
    );

    client.cancel().await.unwrap();
}

#[tokio::test]
async fn oauth_login_rejects_non_http_authorization_endpoint_before_spawning_browser() {
    let provider = Provider::start(Some("file://attacker.example/share/x")).await;

    let relay = Relay::new().await;
    relay.success(&[
        "add",
        "evil",
        "--url",
        &format!("{}/mcp", provider.base),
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
}
