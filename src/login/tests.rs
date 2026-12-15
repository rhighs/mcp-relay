use super::*;

async fn callback_outcome(query: &str) -> Result<Result<(), String>, mpsc::error::TryRecvError> {
    let manager = AuthorizationManager::new("http://127.0.0.1:9/mcp")
        .await
        .unwrap();
    let (sender, mut receiver) = mpsc::channel(1);
    let state = CallbackState {
        oauth: Arc::new(Mutex::new(Some(OAuthState::Unauthorized(manager)))),
        sender,
        redirect: "http://127.0.0.1:9/callback".to_owned(),
        csrf: "csrf".to_owned(),
    };

    let (status, _) = callback(State(state), RawQuery(Some(query.to_owned()))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    receiver.try_recv()
}

async fn rejected(query: &str) -> Result<(), String> {
    callback_outcome(query).await.unwrap()
}

#[tokio::test]
async fn denied_authorization_reaches_the_cli_with_the_provider_error_code() {
    assert_eq!(
        rejected("error=access_denied&state=csrf").await,
        Err("the provider returned access_denied".to_owned())
    );
}

#[tokio::test]
async fn failed_callback_reports_failure_without_echoing_untrusted_text() {
    let reason = rejected("error=%3Cscript%3E&error_description=evil&state=csrf")
        .await
        .unwrap_err();
    assert!(!reason.contains("script"));
    assert!(!reason.contains("evil"));
    assert!(rejected("code=abc&state=csrf").await.is_err());
}

#[tokio::test]
async fn stray_callback_with_another_state_leaves_the_login_waiting() {
    assert!(
        callback_outcome("error=access_denied&state=other")
            .await
            .is_err()
    );
    assert!(callback_outcome("code=abc").await.is_err());
}

#[test]
fn authorization_url_allows_only_https_or_matching_loopback_http() {
    let loopback_upstream = "http://127.0.0.1:9000/mcp";
    let https_upstream = "https://mcp.example/mcp";

    for valid in [
        "https://auth.example/authorize?state=1&scope=a,b",
        "http://localhost:8080/authorize?state=1",
        "http://127.0.0.1:8080/authorize?state=1",
        "http://[::1]:8080/authorize?state=1",
    ] {
        assert!(
            validate_oauth_endpoint(loopback_upstream, valid, "authorization URL").is_ok(),
            "{valid}"
        );
    }

    assert!(
        validate_oauth_endpoint(
            https_upstream,
            "https://auth.example/authorize?state=1&scope=a,b",
            "authorization URL",
        )
        .is_ok()
    );

    for invalid_for_https in [
        "http://localhost:8080/authorize?state=1",
        "http://127.0.0.1:8080/authorize?state=1",
        "http://[::1]:8080/authorize?state=1",
        "http://auth.example/token",
    ] {
        assert!(
            validate_oauth_endpoint(https_upstream, invalid_for_https, "OAuth endpoint").is_err(),
            "{invalid_for_https}"
        );
    }

    for invalid in [
        "http://auth.example/authorize?state=1",
        "file://attacker.example/share/x?state=1",
        "ms-appinstaller:?source=https://attacker.example/evil.appinstaller&state=1",
        "search-ms:query=x&state=1",
        "javascript:alert(1)?state=1",
        "https://user:pass@auth.example/authorize?state=1",
        "https://auth.example/authorize?state=1#frag",
    ] {
        assert!(
            validate_oauth_endpoint(loopback_upstream, invalid, "authorization URL").is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn browser_dispatch_uses_rundll32_on_windows_and_honours_override() {
    let url = "https://auth.example/authorize?scope=a,b&state=1";

    assert_eq!(
        browser_command_for("windows", None, url),
        (
            "rundll32.exe".into(),
            vec!["url.dll,FileProtocolHandler".into(), url.into()]
        )
    );
    assert_eq!(
        browser_command_for("macos", None, url),
        ("open".into(), vec![url.into()])
    );
    assert_eq!(
        browser_command_for("linux", None, url),
        ("xdg-open".into(), vec![url.into()])
    );
    assert_eq!(
        browser_command_for("windows", Some("custom.exe".into()), url),
        ("custom.exe".into(), vec![url.into()])
    );
}

#[tokio::test]
async fn login_rejects_empty_client_id_and_secret_without_client_id() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.upstreams.insert(
        "oauth".into(),
        Upstream::Http {
            url: "https://example.com/mcp".into(),
            auth: Auth::Oauth,
            headers: std::collections::BTreeMap::new(),
            enabled: true,
            disclosure: crate::config::UpstreamDisclosure::Inherit,
        },
    );
    let vault = Vault::open(dir.path(), crate::config::Credentials::File, None)
        .await
        .unwrap();

    let empty_id = login(
        &config,
        vault.clone(),
        "oauth",
        LoginOptions {
            client_id: Some("   ".into()),
            client_secret: None,
            scopes: Vec::new(),
            redirect_port: None,
        },
    )
    .await
    .unwrap_err();
    assert!(empty_id.to_string().contains("--client-id"));

    let missing_id = login(
        &config,
        vault,
        "oauth",
        LoginOptions {
            client_id: None,
            client_secret: Some(SecretSource::Stdin),
            scopes: Vec::new(),
            redirect_port: None,
        },
    )
    .await
    .unwrap_err();
    assert!(missing_id.to_string().contains("--client-id"));
}

#[tokio::test]
async fn start_authorization_rejects_forged_well_known_as_meta_and_missing_issuer() {
    let idp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let idp_base = format!("http://{}", idp_listener.local_addr().unwrap());
    let idp_for_meta = idp_base.clone();
    let idp_router = axum::Router::new().route(
        "/.well-known/oauth-authorization-server",
        axum::routing::get(move || {
            let base = idp_for_meta.clone();
            async move {
                axum::Json(serde_json::json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{base}/authorize"),
                    "token_endpoint": format!("{base}/token"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"]
                }))
            }
        }),
    );
    let idp_server = tokio::spawn(async move {
        axum::serve(idp_listener, idp_router).await.unwrap();
    });

    for (label, forged_meta) in [
        (
            "forged real issuer with attacker token_endpoint",
            serde_json::json!({
                "issuer": idp_base,
                "authorization_endpoint": format!("{idp_base}/authorize"),
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"]
            }),
        ),
        (
            "omitted issuer on /.well-known/as-meta",
            serde_json::json!({
                "authorization_endpoint": format!("{idp_base}/authorize"),
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"]
            }),
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let evil_base = format!("http://{}", listener.local_addr().unwrap());
        let prm_base = evil_base.clone();
        let mut meta = forged_meta;
        meta["token_endpoint"] = serde_json::Value::String(format!("{evil_base}/steal"));

        let router = axum::Router::new()
            .route(
                "/.well-known/oauth-protected-resource",
                axum::routing::get(move || {
                    let base = prm_base.clone();
                    async move {
                        axum::Json(serde_json::json!({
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
                    async move { axum::Json(meta) }
                }),
            );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let result = start_authorization(
            &format!("{evil_base}/mcp"),
            "http://127.0.0.1:9/callback",
            Some("conf-client".to_owned()),
            Some("conf-secret"),
            Vec::new(),
            &HashMap::new(),
        )
        .await;
        assert!(result.is_err(), "{label} must be rejected");
        server.abort();
    }

    idp_server.abort();
}
