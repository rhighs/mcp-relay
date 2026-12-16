use clap::Parser;

use super::*;
use crate::config::UpstreamDisclosure;

#[derive(Debug, Parser)]
struct Harness {
    #[command(subcommand)]
    command: AuthCommand,
}

#[test]
fn cli_enforces_login_client_secret_and_set_header_flag_rules() {
    assert!(
        Harness::try_parse_from([
            "auth",
            "login",
            "api",
            "--client-id",
            "cid",
            "--client-secret-stdin"
        ])
        .is_ok()
    );
    assert!(
        Harness::try_parse_from([
            "auth",
            "login",
            "api",
            "--client-id",
            "cid",
            "--client-secret-prompt",
        ])
        .is_ok()
    );
    assert!(Harness::try_parse_from(["auth", "login", "api", "--client-secret-stdin"]).is_err());
    assert!(Harness::try_parse_from(["auth", "login", "api", "--client-secret-prompt"]).is_err());
    assert!(
        Harness::try_parse_from([
            "auth",
            "login",
            "api",
            "--client-id",
            "cid",
            "--client-secret-stdin",
            "--client-secret-prompt",
        ])
        .is_err()
    );
    assert!(
        Harness::try_parse_from([
            "auth",
            "login",
            "api",
            "--client-id",
            "cid",
            "--client-secret",
            "plaintext",
        ])
        .is_err()
    );
    assert!(Harness::try_parse_from(["auth", "set", "api", "--header", "X-Api-Key"]).is_ok());
    assert!(
        Harness::try_parse_from(["auth", "set", "api", "--header", "X-Api-Key", "--env", "K"])
            .is_err()
    );
}

#[tokio::test]
async fn header_storage_replaces_case_insensitively_and_status_masks_values() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.upstreams.insert(
        "api".into(),
        Upstream::Http {
            url: "https://example.com/mcp".into(),
            auth: Auth::None,
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Inherit,
        },
    );
    config.upstreams.insert(
        "local".into(),
        Upstream::Stdio {
            command: "echo".into(),
            args: Vec::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Inherit,
        },
    );
    let vault = Vault::open(dir.path(), Credentials::File, None)
        .await
        .unwrap();

    assert!(validate_set_target(&config, "local", &SetTarget::Header("X-Key".into())).is_err());
    assert!(
        validate_set_target(&config, "api", &SetTarget::Header("Authorization".into())).is_err()
    );

    let binding =
        validate_set_target(&config, "api", &SetTarget::Header("x-api-key".into())).unwrap();
    store_secret(
        &vault,
        "api",
        &binding,
        SetTarget::Header("x-api-key".into()),
        Zeroizing::new("secret-one".into()),
    )
    .await
    .unwrap();
    store_secret(
        &vault,
        "api",
        &binding,
        SetTarget::Header("X-API-Key".into()),
        Zeroizing::new("secret-two".into()),
    )
    .await
    .unwrap();

    let stored = vault.read_headers("api", &binding).await.unwrap().unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored.get("X-API-Key").map(String::as_str),
        Some("secret-two")
    );

    let line = status_summary("api", &config.upstreams["api"], &vault)
        .await
        .unwrap();
    assert!(line.contains("secret headers: X-API-Key"), "{line}");
    assert!(!line.contains("secret-two"), "{line}");
}
