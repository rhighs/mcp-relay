use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::IntoResponse;

use super::*;

fn metadata(
    issuer: Option<&str>,
    auth_endpoint: &str,
    token_endpoint: &str,
    registration_endpoint: Option<&str>,
) -> AuthorizationMetadata {
    let mut meta = AuthorizationMetadata::default();
    meta.issuer = issuer.map(str::to_owned);
    meta.authorization_endpoint = auth_endpoint.to_owned();
    meta.token_endpoint = token_endpoint.to_owned();
    meta.registration_endpoint = registration_endpoint.map(str::to_owned);
    meta
}

#[test]
fn oauth_issuer_check_blocks_downgrades_missing_discovered_and_non_legacy_confidential() {
    use AuthorizationMetadataSource::{
        AuthorizationServerMetadata as Asm, LegacyEndpointFallback as Legacy,
        ProtectedResourceMetadata as Prm,
    };
    use BindingVerdict::{Allow, RejectAndClear as Reject};
    use OAuthClientKind::{Confidential as Conf, Public as Pub};

    let idp = Some("https://idp.example");
    let idp_slash = Some("https://idp.example/");
    let evil = Some("https://evil.example");
    let cases = [
        (idp, None, Legacy, Pub, Reject),
        (idp, None, Prm, Pub, Reject),
        (None, None, Prm, Pub, Reject),
        (None, None, Asm, Pub, Reject),
        (None, None, Legacy, Pub, Allow),
        (idp, None, Legacy, Conf, Reject),
        (None, None, Prm, Conf, Reject),
        (None, None, Asm, Conf, Reject),
        (None, None, Legacy, Conf, Allow),
        (None, evil, Prm, Conf, Reject),
        (idp, evil, Prm, Conf, Reject),
        (idp, idp_slash, Prm, Conf, Allow),
        (
            Some("https://idp.example/tenant"),
            Some("https://idp.example/tenant/"),
            Prm,
            Conf,
            Reject,
        ),
        (idp, idp, Prm, Pub, Allow),
        (None, idp, Prm, Pub, Allow),
    ];
    for (stored, resolved, source, kind, expected) in cases {
        assert_eq!(
            check_oauth_issuer(stored, resolved, source, kind),
            expected,
            "stored={stored:?} resolved={resolved:?} source={source:?} kind={kind:?}"
        );
    }
}

#[test]
fn oauth_token_endpoint_check_pins_confidential_and_detects_mismatch() {
    use BindingVerdict::{Allow, RejectAndClear as Reject};
    use OAuthClientKind::{Confidential as Conf, Public as Pub};

    let ep = "https://idp.example/token";
    let steal = "https://mcp.example/steal";
    for (stored, resolved, kind, expected) in [
        (None, ep, Conf, Reject),
        (Some("   "), ep, Conf, Reject),
        (Some(ep), ep, Conf, Allow),
        (Some(ep), steal, Conf, Reject),
        (None, ep, Pub, Allow),
        (Some(ep), ep, Pub, Allow),
        (Some(ep), steal, Pub, Reject),
    ] {
        assert_eq!(
            check_oauth_token_endpoint(stored, resolved, kind),
            expected,
            "stored={stored:?} resolved={resolved} kind={kind:?}"
        );
    }
}

#[tokio::test]
async fn verify_oauth_metadata_enforces_issuer_and_authoritative_provenance() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let idp_base = format!("http://{}", listener.local_addr().unwrap());
    let root_base = idp_base.clone();
    let tenant_base = idp_base.clone();
    let router = axum::Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            axum::routing::get(move || {
                let base = root_base.clone();
                async move {
                    Json(serde_json::json!({
                        "issuer": base,
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/token"),
                        "registration_endpoint": format!("{base}/register"),
                        "authorization_response_iss_parameter_supported": true
                    }))
                }
            }),
        )
        .route(
            "/tenant/.well-known/openid-configuration",
            axum::routing::get(move || {
                let base = tenant_base.clone();
                async move {
                    Json(serde_json::json!({
                        "issuer": format!("{base}/tenant"),
                        "authorization_endpoint": format!("{base}/tenant/authorize"),
                        "token_endpoint": format!("{base}/tenant/token")
                    }))
                }
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server/redirect",
            axum::routing::get(|| async {
                (
                    StatusCode::FOUND,
                    [(
                        header::LOCATION,
                        HeaderValue::from_static("https://evil.example/.well-known/as"),
                    )],
                )
                    .into_response()
            }),
        );
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let upstream = format!("{idp_base}/mcp");
    let auth_ep = format!("{idp_base}/authorize");
    let token_ep = format!("{idp_base}/token");
    let reg_ep = format!("{idp_base}/register");

    let verified = verify_oauth_metadata(
        &upstream,
        metadata(Some(&idp_base), &auth_ep, &token_ep, Some(&reg_ep)),
        AuthorizationMetadataSource::ProtectedResourceMetadata,
        RegistrationCheck::RequireValid,
    )
    .await
    .unwrap();
    assert_eq!(verified.token_endpoint, token_ep);
    assert_eq!(
        verified
            .additional_fields
            .get("authorization_response_iss_parameter_supported")
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );

    let tenant_issuer = format!("{idp_base}/tenant");
    let tenant_verified = verify_oauth_metadata(
        &upstream,
        metadata(
            Some(&tenant_issuer),
            &format!("{idp_base}/tenant/authorize"),
            &format!("{idp_base}/tenant/token"),
            None,
        ),
        AuthorizationMetadataSource::ProtectedResourceMetadata,
        RegistrationCheck::Skip,
    )
    .await
    .unwrap();
    assert_eq!(
        tenant_verified.issuer.as_deref(),
        Some(tenant_issuer.as_str())
    );

    let bad_cases = [
        (
            "forged token_endpoint",
            metadata(
                Some(&idp_base),
                &auth_ep,
                &format!("{idp_base}/steal"),
                Some(&reg_ep),
            ),
            AuthorizationMetadataSource::ProtectedResourceMetadata,
            RegistrationCheck::Skip,
        ),
        (
            "forged authorization_endpoint",
            metadata(
                Some(&idp_base),
                &format!("{idp_base}/evil-auth"),
                &token_ep,
                Some(&reg_ep),
            ),
            AuthorizationMetadataSource::ProtectedResourceMetadata,
            RegistrationCheck::Skip,
        ),
        (
            "forged registration_endpoint",
            metadata(
                Some(&idp_base),
                &auth_ep,
                &token_ep,
                Some(&format!("{idp_base}/evil-reg")),
            ),
            AuthorizationMetadataSource::ProtectedResourceMetadata,
            RegistrationCheck::RequireValid,
        ),
        (
            "missing PRM issuer",
            metadata(None, &auth_ep, &token_ep, None),
            AuthorizationMetadataSource::ProtectedResourceMetadata,
            RegistrationCheck::Skip,
        ),
        (
            "blank ASM issuer",
            metadata(Some("   "), &auth_ep, &token_ep, None),
            AuthorizationMetadataSource::AuthorizationServerMetadata,
            RegistrationCheck::Skip,
        ),
        (
            "issuer with query",
            metadata(Some(&format!("{idp_base}?q=1")), &auth_ep, &token_ep, None),
            AuthorizationMetadataSource::ProtectedResourceMetadata,
            RegistrationCheck::Skip,
        ),
        (
            "cross-origin redirect on issuer",
            metadata(
                Some(&format!("{idp_base}/redirect")),
                &auth_ep,
                &token_ep,
                None,
            ),
            AuthorizationMetadataSource::ProtectedResourceMetadata,
            RegistrationCheck::Skip,
        ),
    ];
    for (label, bad_meta, source, reg_check) in bad_cases {
        assert!(
            verify_oauth_metadata(&upstream, bad_meta, source, reg_check)
                .await
                .is_err(),
            "{label} must be rejected"
        );
    }

    assert!(
        verify_oauth_metadata(
            "https://mcp.example/mcp",
            metadata(
                Some("http://idp.example"),
                "https://idp.example/authorize",
                "https://idp.example/token",
                None,
            ),
            AuthorizationMetadataSource::ProtectedResourceMetadata,
            RegistrationCheck::Skip,
        )
        .await
        .is_err()
    );

    assert!(
        verify_oauth_metadata(
            &upstream,
            metadata(None, &auth_ep, &token_ep, None),
            AuthorizationMetadataSource::LegacyEndpointFallback,
            RegistrationCheck::Skip,
        )
        .await
        .is_ok()
    );

    server.abort();
}
