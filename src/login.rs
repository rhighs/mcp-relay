use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use rmcp::transport::auth::{
    AuthorizationManager, AuthorizationRequest, CredentialStore, InMemoryCredentialStore,
    OAuthState,
};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::config::{Auth, Config, Upstream};
use crate::storage::Credentials;

#[derive(Clone)]
struct CallbackState {
    oauth: Arc<Mutex<OAuthState>>,
    sender: mpsc::Sender<Result<(), String>>,
    redirect: String,
    csrf: String,
}

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) async fn login(
    home: &Path,
    vault: crate::vault::Vault,
    name: &str,
    client_id: Option<String>,
    scopes: Vec<String>,
) -> Result<()> {
    let config = Config::load(home).await?;
    let Some(Upstream::Http {
        url,
        auth: Auth::Oauth,
    }) = config.upstreams.get(name)
    else {
        bail!("server {name} is not an HTTP OAuth upstream; add it with --url and --auth oauth");
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let redirect = format!("http://{}/callback", listener.local_addr()?);
    let mut manager = AuthorizationManager::new(url).await?;
    let destination = Credentials::new(vault.clone(), name, url);
    let staging = InMemoryCredentialStore::new();
    manager.set_credential_store(staging.clone());
    let mut oauth = OAuthState::Unauthorized(manager);
    let mut request = AuthorizationRequest::new(&redirect)
        .with_client_name("mcp-relay")
        .with_initial_scope_selection();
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
    let authorization_url = parsed_url.to_string();
    let csrf = query_value(parsed_url.query().unwrap_or_default(), "state")
        .context("authorization URL has no state")?;
    let (sender, mut receiver) = mpsc::channel(1);
    let state = CallbackState {
        oauth: Arc::new(Mutex::new(oauth)),
        sender,
        redirect,
        csrf,
    };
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
    println!("Authorize {name}:\n{authorization_url}");
    let (program, args) = browser_command(
        std::env::var_os("BROWSER").filter(|value| !value.is_empty()),
        &authorization_url,
    );
    let _ = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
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
    if tokio::time::timeout(Duration::from_secs(2), &mut server)
        .await
        .is_err()
    {
        server.abort();
        let _ = server.await;
    }
    outcome?;
    let credentials = staging
        .load()
        .await?
        .context("OAuth returned no credentials")?;
    let _guard = vault.lock(name, crate::storage::LOCK_WAIT).await?;
    destination.save(credentials).await?;
    println!("Authenticated {name}. Restart the relay to use the new credential.");
    Ok(())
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
    let mut oauth = oauth.lock().await;
    let callback_url = format!("{redirect}?{query}");
    if oauth.handle_callback_url(&callback_url).await.is_err() {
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
    let local = url
        .host_str()
        .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "[::1]");
    if url.scheme() != "https" && !(url.scheme() == "http" && local) {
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
            && code.len() <= 64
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
            oauth: Arc::new(Mutex::new(OAuthState::Unauthorized(manager))),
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
