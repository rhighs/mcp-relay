use std::future::IntoFuture;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

use crate::config::Disclosure;
use crate::gateway::{Gateway, Selection};
use crate::reload::{ReloadSignal, Reloader, load_initial};

pub(crate) const SHUTDOWN_DRAIN: Duration = Duration::from_secs(10);

pub(crate) const BIND_RETRY: Duration = Duration::from_secs(SHUTDOWN_DRAIN.as_secs() + 2);

const MAX_REQUEST_BODY_BYTES: usize = 1024 * 1024;

const BIND_POLL: Duration = Duration::from_millis(100);

pub(crate) async fn run(
    home: &Path,
    key_file: Option<&Path>,
    disclosure: Option<Disclosure>,
) -> Result<()> {
    let loaded = load_initial(home, disclosure).await?;
    let listen = loaded.config.listen;
    let vault = crate::vault::Vault::open(home, loaded.config.credentials, key_file).await?;
    let token_bytes = crate::relay::access_token(&vault).await?;
    let token = Arc::<str>::from(std::str::from_utf8(&token_bytes)?);
    drop(token_bytes);

    let gateway = Gateway::new(&loaded.config, vault.clone());
    let reloader = Reloader::new(
        home.to_path_buf(),
        loaded,
        disclosure,
        vault,
        gateway.clone(),
    )
    .await;
    let reload_signal = ReloadSignal::register();

    let mcp_stop = CancellationToken::new();
    let service = StreamableHttpService::new(
        {
            let gateway = gateway.clone();
            move || Ok(gateway.clone())
        },
        NeverSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_cancellation_token(mcp_stop.child_token())
            .with_max_request_body_bytes(MAX_REQUEST_BODY_BYTES)
            .with_json_response(true)
            .with_legacy_session_mode(false),
    );

    let profiles = gateway.clone();
    let mcp = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn(move |request, next| {
            select_profile(profiles.profile_names(), request, next)
        }))
        .layer(middleware::from_fn_with_state(
            reloader.clone(),
            sync_before_mcp,
        ));
    let router = axum::Router::new()
        .merge(mcp)
        .route("/health", axum::routing::get(|| async { "ok" }))
        .layer(middleware::from_fn_with_state(token, authorize));

    let listener = bind(listen).await?;
    tracing::info!(address = %listener.local_addr()?, "relay listening");

    let watch_stop = CancellationToken::new();
    let watcher = tokio::spawn(reloader.watch(watch_stop.child_token(), reload_signal));

    let http_stop = CancellationToken::new();
    let stopped = http_stop.clone();
    let server = axum::serve(listener, router)
        .with_graceful_shutdown(async move { stopped.cancelled().await })
        .into_future();
    tokio::pin!(server);

    let result = tokio::select! {
        result = &mut server => result,
        () = signal() => {
            http_stop.cancel();
            match tokio::time::timeout(SHUTDOWN_DRAIN, &mut server).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::warn!("forced HTTP shutdown after grace period");
                    Ok(())
                }
            }
        }
    };

    watch_stop.cancel();
    let _ = watcher.await;
    mcp_stop.cancel();
    gateway.close().await;

    result.context("serve HTTP")
}

async fn sync_before_mcp(
    State(reloader): State<Reloader>,
    request: Request,
    next: Next,
) -> Response {
    reloader.sync().await;
    next.run(request).await
}

async fn select_profile(profiles: Vec<String>, mut request: Request, next: Next) -> Response {
    let Some(selection) = selection(request.uri().path(), &profiles) else {
        let body = serde_json::json!({"error": "unknown profile", "profiles": profiles});
        return (StatusCode::NOT_FOUND, axum::Json(body)).into_response();
    };
    request.extensions_mut().insert(selection);
    next.run(request).await
}

fn selection(path: &str, profiles: &[String]) -> Option<Selection> {
    let rest = path.strip_prefix("/mcp")?;
    if rest.is_empty() {
        return Some(Selection::Root);
    }
    let segment = rest.strip_prefix('/').filter(|seg| !seg.contains('/'))?;
    let selection = Selection::parse(Some(segment)).ok()?;
    match &selection {
        Selection::Profiles(names) if !names.iter().all(|name| profiles.contains(name)) => None,
        _ => Some(selection),
    }
}

async fn bind(addr: std::net::SocketAddr) -> Result<tokio::net::TcpListener> {
    let deadline = tokio::time::Instant::now() + BIND_RETRY;

    loop {
        match tokio::net::TcpListener::bind(addr).await {
            Err(err)
                if err.kind() == std::io::ErrorKind::AddrInUse
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(BIND_POLL).await;
            }
            res => return res.context("bind listener"),
        }
    }
}

async fn signal() {
    #[cfg(windows)]
    {
        use tokio::signal::windows;

        if let (Ok(mut brk), Ok(mut close), Ok(mut shutdown), Ok(mut logoff)) = (
            windows::ctrl_break(),
            windows::ctrl_close(),
            windows::ctrl_shutdown(),
            windows::ctrl_logoff(),
        ) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = brk.recv() => {}
                _ = close.recv() => {}
                _ = shutdown.recv() => {}
                _ = logoff.recv() => {}
            }
            return;
        }
    }

    #[cfg(unix)]
    {
        let terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
        if let Ok(mut terminate) = terminate {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }

    let _ = tokio::signal::ctrl_c().await;
}

async fn authorize(State(token): State<Arc<str>>, request: Request, next: Next) -> Response {
    if request.headers().contains_key("origin") {
        return StatusCode::FORBIDDEN.into_response();
    }

    let host = request
        .headers()
        .get("host")
        .and_then(|value| value.to_str().ok())
        .or_else(|| {
            request
                .uri()
                .authority()
                .map(axum::http::uri::Authority::as_str)
        })
        .unwrap_or_default();
    if !allowed_host(host) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let supplied = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_credentials);
    if !supplied.is_some_and(|supplied| token_matches(token.trim().as_bytes(), supplied.as_bytes()))
    {
        return (StatusCode::UNAUTHORIZED, [("www-authenticate", "Bearer")]).into_response();
    }

    next.run(request).await
}

fn allowed_host(value: &str) -> bool {
    let Ok(authority) = value.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    if authority.as_str().contains('@') {
        return false;
    }

    let host = authority.host();
    if !(host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]") {
        return false;
    }

    let rest = &authority.as_str()[host.len()..];
    rest.is_empty()
        || rest
            .strip_prefix(':')
            .is_some_and(|port| !port.is_empty() && port.parse::<u16>().is_ok())
}

fn bearer_credentials(value: &str) -> Option<&str> {
    let (scheme, credentials) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| credentials.trim_start_matches(' '))
}

fn token_matches(expected: &[u8], supplied: &[u8]) -> bool {
    expected.ct_eq(supplied).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec!["analytics".into(), "sre".into()]
    }

    #[test]
    fn selection_follows_the_path() {
        let profiles = |names: &[&str]| {
            Some(Selection::Profiles(
                names.iter().map(|name| (*name).to_owned()).collect(),
            ))
        };
        assert_eq!(selection("/mcp", &names()), Some(Selection::Root));
        assert_eq!(selection("/mcp/sre", &names()), profiles(&["sre"]));
        assert_eq!(
            selection("/mcp/sre+analytics", &names()),
            profiles(&["sre", "analytics"])
        );

        for path in [
            "/mcp/unknown",
            "/mcp/sre+unknown",
            "/mcp/",
            "/mcp/+",
            "/mcp/sre+",
            "/mcp/SRE",
            "/mcp/%3Cscript%3E",
            "/mcp/sre/extra",
            "/mcp//sre",
            "/mcpx",
        ] {
            assert_eq!(selection(path, &names()), None, "{path}");
        }
    }

    #[tokio::test]
    async fn middleware_inserts_selection_or_lists_profiles() {
        let echo = |axum::Extension(selection): axum::Extension<Selection>| async move {
            format!("{selection:?}")
        };
        let router = axum::Router::new()
            .nest_service("/mcp", axum::routing::any(echo))
            .layer(middleware::from_fn(|request, next| {
                select_profile(names(), request, next)
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, router).into_future());
        let http = reqwest::Client::new();
        let get = |path: &str| http.get(format!("{base}{path}")).send();

        let res = get("/mcp").await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.text().await.unwrap(), "Root");
        let res = get("/mcp/sre+analytics").await.unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(
            res.text().await.unwrap(),
            format!(
                "{:?}",
                Selection::Profiles(vec!["sre".into(), "analytics".into()])
            )
        );

        for path in ["/mcp/unknown", "/mcp/%3Cb%3E", "/mcp/sre/extra"] {
            let res = get(path).await.unwrap();
            assert_eq!(res.status(), 404, "{path}");
            let body: serde_json::Value = res.json().await.unwrap();
            assert_eq!(
                body,
                serde_json::json!({"error": "unknown profile", "profiles": ["analytics", "sre"]})
            );
        }
    }

    #[test]
    fn bearer_comparison_rejects_prefix_and_empty() {
        assert!(token_matches(b"secret", b"secret"));

        for invalid in [b"".as_slice(), b"secre", b"secret-extra", b"Secret"] {
            assert!(!token_matches(b"secret", invalid));
        }
    }

    #[test]
    fn bearer_scheme_is_case_insensitive_and_allows_extra_spaces() {
        for header in [
            "Bearer secret",
            "bearer secret",
            "BEARER secret",
            "Bearer   secret",
        ] {
            assert_eq!(bearer_credentials(header), Some("secret"), "{header:?}");
        }

        for header in ["Bearer", "Bearersecret", "Basic secret", "Token secret"] {
            assert_eq!(bearer_credentials(header), None, "{header:?}");
        }
    }

    #[test]
    fn allowed_host_handles_case_and_rejects_invalid_authorities() {
        for valid in [
            "localhost",
            "LOCALHOST:7811",
            "127.0.0.1",
            "127.0.0.1:7811",
            "[::1]",
            "[::1]:7811",
        ] {
            assert!(allowed_host(valid), "rejected {valid}");
        }

        for invalid in [
            "",
            "attacker.example",
            "localhost:evil",
            "user@localhost:7811",
            "127.0.0.1.evil.test:7811",
        ] {
            assert!(!allowed_host(invalid), "accepted {invalid}");
        }
    }
}
