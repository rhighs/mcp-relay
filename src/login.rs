use std::path::Path;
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

type CallbackState = (Arc<Mutex<OAuthState>>, mpsc::Sender<()>, String);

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
        bail!("login requires an HTTP upstream with OAuth authentication");
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let redirect = format!("http://{}/callback", listener.local_addr()?);
    let mut manager = AuthorizationManager::new(url).await?;
    let destination = Credentials::new(vault, name, url);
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
    let (sender, mut receiver) = mpsc::channel(1);
    let state = (Arc::new(Mutex::new(oauth)), sender, redirect);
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
    let browser = std::env::var_os("BROWSER").unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            "open".into()
        } else {
            "xdg-open".into()
        }
    });
    let _ = tokio::process::Command::new(browser)
        .arg(&authorization_url)
        .status()
        .await;
    let outcome = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(300), receiver.recv()) => {
            match result {
                Ok(Some(())) => Ok(()),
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
    destination.save(credentials).await?;
    println!("Authenticated {name}. Restart the relay to use the new credential.");
    Ok(())
}

async fn callback(
    State((oauth, sender, redirect)): State<CallbackState>,
    RawQuery(query): RawQuery,
) -> (StatusCode, &'static str) {
    let Some(query) = query else {
        return (StatusCode::BAD_REQUEST, "Missing authorization response");
    };
    let mut oauth = oauth.lock().await;
    let callback_url = format!("{redirect}?{query}");
    if oauth.handle_callback_url(&callback_url).await.is_err() {
        return (
            StatusCode::BAD_REQUEST,
            "Authorization rejected. Return to the terminal and retry login.",
        );
    }
    let _ = sender.try_send(());
    (StatusCode::OK, "Connected. You can close this tab.")
}
