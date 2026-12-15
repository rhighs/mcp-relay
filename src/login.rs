use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use rmcp::transport::auth::{
    AuthorizationManager, AuthorizationRequest, CredentialStore, InMemoryCredentialStore,
    OAuthState,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::{Auth, Config, Upstream, is_https_or_loopback};
use crate::storage::OAuthStore;
use crate::vault::Vault;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_OAUTH_ERROR_LEN: usize = 64;

#[derive(Clone)]
struct CallbackState {
    oauth: Arc<Mutex<Option<OAuthState>>>,
    sender: mpsc::Sender<Result<(), String>>,
    redirect: String,
    csrf: String,
}

impl fmt::Debug for CallbackState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CallbackState")
            .field("redirect", &self.redirect)
            .finish_non_exhaustive()
    }
}

struct PendingLogin {
    oauth: OAuthState,
    staging: InMemoryCredentialStore,
    authorization_url: String,
    csrf: String,
}

pub(crate) async fn login(
    config: &Config,
    vault: Vault,
    name: &str,
    client_id: Option<String>,
    scopes: Vec<String>,
    redirect_port: Option<u16>,
) -> Result<()> {
    let Some(
        upstream @ Upstream::Http {
            url,
            auth: Auth::Oauth,
            ..
        },
    ) = config.upstreams.get(name)
    else {
        bail!("server {name} is not an HTTP OAuth upstream; add it with --url and --auth oauth");
    };
    let binding = upstream.binding(name)?;

    let bind_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, redirect_port.unwrap_or(0));
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let redirect = format!("http://{}/callback", listener.local_addr()?);
    let pending = start_authorization(url, &redirect, client_id, scopes).await?;

    let (sender, receiver) = mpsc::channel(1);
    let state = CallbackState {
        oauth: Arc::new(Mutex::new(Some(pending.oauth))),
        sender,
        redirect,
        csrf: pending.csrf,
    };

    println!("Authorize {name}:\n{}", pending.authorization_url);
    open_browser(&pending.authorization_url);

    await_callback(listener, state, receiver).await?;

    let credentials = pending
        .staging
        .load()
        .await?
        .context("OAuth returned no credentials")?;
    let destination = OAuthStore::new(vault.clone(), name, binding);

    let _guard = vault.lock(name, crate::storage::LOCK_WAIT).await?;
    destination.save(credentials).await?;

    println!("Authenticated {name}. Restart the relay to use the new credential.");
    Ok(())
}

async fn start_authorization(
    url: &str,
    redirect: &str,
    client_id: Option<String>,
    scopes: Vec<String>,
) -> Result<PendingLogin> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let challenge = crate::upstream::probe_oauth_challenge(&http, url).await;

    let mut manager = AuthorizationManager::new(url).await?;
    let staging = InMemoryCredentialStore::new();
    manager.set_credential_store(staging.clone());

    let mut oauth = OAuthState::Unauthorized(manager);
    let mut request = AuthorizationRequest::new(redirect)
        .with_client_name("mcp-relay")
        .with_initial_scope_selection();
    if let Some(challenge) = challenge {
        request = request.with_challenge(challenge);
    }
    if let Some(client_id) = client_id {
        request = request.with_preregistered_client(client_id);
    }
    if !scopes.is_empty() {
        request = request.with_scopes(scopes);
    }

    oauth
        .start_authorization(request)
        .await
        .context("discover/register OAuth client")?;

    let authorization_url = oauth.get_authorization_url().await?;
    let parsed_url = url::Url::parse(&authorization_url)?;
    validate_authorization_url(&parsed_url)?;

    let csrf = query_value(parsed_url.query().unwrap_or_default(), "state")
        .context("authorization URL has no state")?;

    Ok(PendingLogin {
        oauth,
        staging,
        authorization_url: parsed_url.to_string(),
        csrf,
    })
}

fn open_browser(authorization_url: &str) {
    let (program, args) = browser_command(
        std::env::var_os("BROWSER").filter(|value| !value.is_empty()),
        authorization_url,
    );

    let _ = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

async fn await_callback(
    listener: tokio::net::TcpListener,
    state: CallbackState,
    mut receiver: mpsc::Receiver<Result<(), String>>,
) -> Result<()> {
    let router = axum::Router::new()
        .route("/callback", axum::routing::get(callback))
        .with_state(state);

    let cancellation = CancellationToken::new();
    let stopped = cancellation.clone();
    let mut server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move { stopped.cancelled().await })
            .await
    });

    let outcome = tokio::select! {
        result = tokio::time::timeout(LOGIN_TIMEOUT, receiver.recv()) => {
            match result {
                Ok(Some(Ok(()))) => Ok(()),
                Ok(Some(Err(reason))) => Err(anyhow::anyhow!("browser login failed: {reason}")),
                Ok(None) => Err(anyhow::anyhow!("callback closed unexpectedly")),
                Err(_) => Err(anyhow::anyhow!("browser login timed out")),
            }
        }
        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("login cancelled")),
    };

    cancellation.cancel();
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut server)
        .await
        .is_err()
    {
        server.abort();
        let _ = server.await;
    }

    outcome
}

async fn callback(
    State(CallbackState {
        oauth,
        sender,
        redirect,
        csrf,
    }): State<CallbackState>,
    RawQuery(query): RawQuery,
) -> (StatusCode, &'static str) {
    let Some(query) = query else {
        return (StatusCode::BAD_REQUEST, "Missing authorization response");
    };

    if query_value(&query, "state").as_deref() != Some(csrf.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            "Authorization response does not belong to this login",
        );
    }

    let Some(mut oauth) = oauth.lock().unwrap_or_else(PoisonError::into_inner).take() else {
        return (
            StatusCode::BAD_REQUEST,
            "Authorization response already processed",
        );
    };

    let callback_url = format!("{redirect}?{query}");
    if let Err(error) = oauth.handle_callback_url(&callback_url).await {
        tracing::warn!(error = %error, "OAuth callback failed");
        let _ = sender.try_send(Err(rejection(&query)));
        return (
            StatusCode::BAD_REQUEST,
            "Authorization rejected. Return to the terminal and retry login.",
        );
    }

    let _ = sender.try_send(Ok(()));
    (StatusCode::OK, "Connected. You can close this tab.")
}

fn validate_authorization_url(url: &url::Url) -> Result<()> {
    if !is_https_or_loopback(url) {
        bail!("authorization URL requires HTTPS, except loopback HTTP");
    }

    Ok(())
}

fn browser_command(
    override_browser: Option<std::ffi::OsString>,
    url: &str,
) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    browser_command_for(std::env::consts::OS, override_browser, url)
}

fn browser_command_for(
    os: &str,
    override_browser: Option<std::ffi::OsString>,
    url: &str,
) -> (std::ffi::OsString, Vec<std::ffi::OsString>) {
    if let Some(browser) = override_browser {
        return (browser, vec![url.into()]);
    }

    match os {
        "macos" => ("open".into(), vec![url.into()]),
        "windows" => (
            "rundll32.exe".into(),
            vec!["url.dll,FileProtocolHandler".into(), url.into()],
        ),
        _ => ("xdg-open".into(), vec![url.into()]),
    }
}

fn query_value(query: &str, name: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn rejection(query: &str) -> String {
    let error = query_value(query, "error").filter(|code| {
        !code.is_empty()
            && code.len() <= MAX_OAUTH_ERROR_LEN
            && code
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    });

    match error {
        Some(code) => format!("the provider returned {code}"),
        None => "the authorization response was rejected or the token exchange failed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn callback_outcome(
        query: &str,
    ) -> Result<Result<(), String>, mpsc::error::TryRecvError> {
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
    fn authorization_url_allows_only_https_or_loopback_http() {
        for valid in [
            "https://auth.example/authorize?state=1&scope=a,b",
            "http://localhost:8080/authorize?state=1",
            "http://127.0.0.1:8080/authorize?state=1",
            "http://[::1]:8080/authorize?state=1",
        ] {
            let parsed = url::Url::parse(valid).unwrap();
            assert!(validate_authorization_url(&parsed).is_ok(), "{valid}");
        }

        for invalid in [
            "http://auth.example/authorize?state=1",
            "file://attacker.example/share/x?state=1",
            "ms-appinstaller:?source=https://attacker.example/evil.appinstaller&state=1",
            "search-ms:query=x&state=1",
            "javascript:alert(1)?state=1",
        ] {
            let parsed = url::Url::parse(invalid).unwrap();
            assert!(validate_authorization_url(&parsed).is_err(), "{invalid}");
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
}
