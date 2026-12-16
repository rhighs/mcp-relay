use std::collections::BTreeMap;

use super::*;
use crate::config::{Auth, Upstream, UpstreamDisclosure};
use crate::vault::{CREDENTIALS_FILE, keygen};

fn http_upstream(url: &str, auth: Auth) -> Upstream {
    Upstream::Http {
        url: url.into(),
        auth,
        headers: BTreeMap::new(),
        enabled: true,
        disclosure: UpstreamDisclosure::Inherit,
    }
}

async fn setup(
    home: &Path,
    key: Option<&Path>,
    disclosure: Option<Disclosure>,
) -> (Vault, Gateway, Reloader) {
    let loaded = load_initial(home, disclosure).await.unwrap();
    let vault = Vault::open(home, loaded.config.credentials, key)
        .await
        .unwrap();
    let gateway = Gateway::new(&loaded.config, vault.clone());
    let reloader = Reloader::new(
        home.into(),
        loaded,
        disclosure,
        vault.clone(),
        gateway.clone(),
    )
    .await;
    (vault, gateway, reloader)
}

async fn write_oauth(vault: &Vault, binding: &str, token: &str) {
    vault
        .write_json(
            "oauth",
            binding,
            &serde_json::json!({"access_token": token}),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn skips_invalid_config_recovers_and_preserves_disclosure_override() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.upstreams.insert(
        "alpha".into(),
        http_upstream("https://alpha.test/mcp", Auth::Bearer),
    );
    config.save(dir.path()).await.unwrap();

    let (_, gateway, reloader) = setup(dir.path(), None, Some(Disclosure::Progressive)).await;
    let original = gateway.connection("alpha").unwrap();
    assert_eq!(gateway.disclosure(), Disclosure::Progressive);

    tokio::fs::write(dir.path().join("config.toml"), b"broken = [toml")
        .await
        .unwrap();
    reloader.sync().await;
    assert!(
        gateway
            .connection("alpha")
            .unwrap()
            .same_instance(&original)
    );
    assert!(!original.is_closed());
    assert_eq!(gateway.disclosure(), Disclosure::Progressive);

    config.upstreams.insert(
        "beta".into(),
        http_upstream("https://beta.test/mcp", Auth::Bearer),
    );
    config.disclosure = Disclosure::Flat;
    config.listen = "127.0.0.1:7999".parse().unwrap();
    config.credentials = Credentials::Vault;
    config.save(dir.path()).await.unwrap();

    reloader.sync().await;
    assert!(
        gateway
            .connection("alpha")
            .unwrap()
            .same_instance(&original)
    );
    assert!(gateway.connection("beta").is_some());
    assert_eq!(gateway.disclosure(), Disclosure::Progressive);
    gateway.close().await;
}

#[tokio::test]
async fn absorbs_self_writes_evicts_external_updates_and_skips_invalid_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    keygen(&key).await.unwrap();

    for (sub, storage, key_file) in [
        ("file", Credentials::File, None),
        ("vault", Credentials::Vault, Some(key.as_path())),
    ] {
        let home = dir.path().join(sub);
        let upstream = http_upstream("https://oauth.test/mcp", Auth::Oauth);
        let binding = upstream.binding("oauth").unwrap();
        let mut config = Config {
            credentials: storage,
            ..Config::default()
        };
        config.upstreams.insert("oauth".into(), upstream);
        config.save(&home).await.unwrap();

        let external = Vault::open(&home, storage, key_file).await.unwrap();
        write_oauth(&external, &binding, "v1").await;

        let (daemon, gateway, reloader) = setup(&home, key_file, None).await;
        let first = gateway.connection("oauth").unwrap();

        write_oauth(&daemon, &binding, "v2").await;
        reloader.sync().await;
        assert!(gateway.connection("oauth").unwrap().same_instance(&first));
        assert!(!first.is_closed());

        write_oauth(&external, &binding, "v3").await;
        reloader.sync().await;
        let second = gateway.connection("oauth").unwrap();
        assert!(!second.same_instance(&first));
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(first.is_closed());

        external.remove("oauth").await.unwrap();
        reloader.sync().await;
        let third = gateway.connection("oauth").unwrap();
        assert!(!third.same_instance(&second));
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(second.is_closed());

        if storage == Credentials::File {
            crate::storage::write_private(&home.join(CREDENTIALS_FILE), b"\"ghp_secret_token\"")
                .await
                .unwrap();
            reloader.sync().await;
            assert!(gateway.connection("oauth").unwrap().same_instance(&third));
            assert!(!third.is_closed());
        }

        gateway.close().await;
    }
}

#[tokio::test]
async fn unreadable_encrypted_entry_fails_closed_without_blocking_startup_or_other_upstreams() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    keygen(&key).await.unwrap();

    let home = dir.path().join("vault-home");
    let alpha = http_upstream("https://alpha.test/mcp", Auth::Bearer);
    let beta = http_upstream("https://beta.test/mcp", Auth::Bearer);
    let alpha_binding = alpha.binding("alpha").unwrap();
    let beta_binding = beta.binding("beta").unwrap();
    let mut config = Config {
        credentials: Credentials::Vault,
        ..Config::default()
    };
    config.upstreams.insert("alpha".into(), alpha);
    config.upstreams.insert("beta".into(), beta);
    config.save(&home).await.unwrap();

    let external = Vault::open(&home, Credentials::Vault, Some(&key))
        .await
        .unwrap();
    external
        .write("beta", &beta_binding, b"beta-v1")
        .await
        .unwrap();
    std::fs::create_dir_all(home.join("vault/alpha.enc")).unwrap();

    let (_, gateway, reloader) = setup(&home, Some(&key), None).await;
    let beta_initial = gateway.connection("beta").unwrap();

    external
        .write("beta", &beta_binding, b"beta-v2")
        .await
        .unwrap();
    reloader.sync().await;
    let beta_rotated = gateway.connection("beta").unwrap();
    assert!(!beta_rotated.same_instance(&beta_initial));
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(beta_initial.is_closed());

    std::fs::remove_dir(home.join("vault/alpha.enc")).unwrap();
    external
        .write("alpha", &alpha_binding, b"alpha-v1")
        .await
        .unwrap();
    reloader.sync().await;
    let alpha_live = gateway.connection("alpha").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(
            home.join("vault/alpha.enc"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }
    #[cfg(not(unix))]
    {
        std::fs::remove_file(home.join("vault/alpha.enc")).unwrap();
        std::fs::create_dir(home.join("vault/alpha.enc")).unwrap();
    }

    reloader.sync().await;
    let alpha_after_bad = gateway.connection("alpha").unwrap();
    assert!(!alpha_after_bad.same_instance(&alpha_live));
    assert!(
        gateway
            .connection("beta")
            .unwrap()
            .same_instance(&beta_rotated)
    );
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(alpha_live.is_closed());

    reloader.sync().await;
    assert!(
        gateway
            .connection("alpha")
            .unwrap()
            .same_instance(&alpha_after_bad)
    );

    external.remove("beta").await.unwrap();
    reloader.sync().await;
    let beta_logged_out = gateway.connection("beta").unwrap();
    assert!(!beta_logged_out.same_instance(&beta_rotated));
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(beta_rotated.is_closed());

    gateway.close().await;
}

#[tokio::test]
async fn unreadable_plaintext_credentials_fail_closed_without_churn_and_recover() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("file-home");
    let bearer = http_upstream("https://bearer.test/mcp", Auth::Bearer);
    let stdio = Upstream::Stdio {
        command: "npx".into(),
        args: vec!["server".into()],
        enabled: true,
        disclosure: UpstreamDisclosure::Inherit,
    };
    let bearer_binding = bearer.binding("bearer").unwrap();
    let stdio_binding = stdio.binding("stdio").unwrap();

    let mut config = Config::default();
    assert_eq!(config.credentials, Credentials::File);
    config.upstreams.insert("bearer".into(), bearer);
    config.upstreams.insert("stdio".into(), stdio);
    config.save(&home).await.unwrap();

    let external = Vault::open(&home, Credentials::File, None).await.unwrap();
    external
        .write("bearer", &bearer_binding, b"bearer-v1")
        .await
        .unwrap();
    external
        .write_json(
            "stdio",
            &stdio_binding,
            &serde_json::json!({"API_KEY": "secret-v1"}),
        )
        .await
        .unwrap();

    let (_, gateway, reloader) = setup(&home, None, None).await;
    let bearer_live = gateway.connection("bearer").unwrap();
    let stdio_live = gateway.connection("stdio").unwrap();

    let credentials_path = home.join(CREDENTIALS_FILE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(&credentials_path, std::fs::Permissions::from_mode(0o644))
            .unwrap();
    }
    #[cfg(not(unix))]
    {
        std::fs::remove_file(&credentials_path).unwrap();
        std::fs::create_dir(&credentials_path).unwrap();
    }

    reloader.sync().await;
    let bearer_after_bad = gateway.connection("bearer").unwrap();
    let stdio_after_bad = gateway.connection("stdio").unwrap();
    assert!(!bearer_after_bad.same_instance(&bearer_live));
    assert!(!stdio_after_bad.same_instance(&stdio_live));
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(bearer_live.is_closed());
    assert!(stdio_live.is_closed());

    reloader.sync().await;
    assert!(
        gateway
            .connection("bearer")
            .unwrap()
            .same_instance(&bearer_after_bad)
    );
    assert!(
        gateway
            .connection("stdio")
            .unwrap()
            .same_instance(&stdio_after_bad)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(&credentials_path, std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    #[cfg(not(unix))]
    {
        std::fs::remove_dir(&credentials_path).unwrap();
        external
            .write("bearer", &bearer_binding, b"bearer-v1")
            .await
            .unwrap();
        external
            .write_json(
                "stdio",
                &stdio_binding,
                &serde_json::json!({"API_KEY": "secret-v1"}),
            )
            .await
            .unwrap();
    }

    reloader.sync().await;
    let bearer_recovered = gateway.connection("bearer").unwrap();
    let stdio_recovered = gateway.connection("stdio").unwrap();
    assert!(!bearer_recovered.same_instance(&bearer_after_bad));
    assert!(!stdio_recovered.same_instance(&stdio_after_bad));

    crate::storage::write_private(&credentials_path, b"{broken")
        .await
        .unwrap();
    reloader.sync().await;
    assert!(
        gateway
            .connection("bearer")
            .unwrap()
            .same_instance(&bearer_recovered)
    );
    assert!(
        gateway
            .connection("stdio")
            .unwrap()
            .same_instance(&stdio_recovered)
    );
    assert!(!bearer_recovered.is_closed());
    assert!(!stdio_recovered.is_closed());

    gateway.close().await;
}

#[tokio::test]
async fn profile_only_edit_swaps_filter_without_evicting_connections() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.upstreams.insert(
        "alpha".into(),
        http_upstream("https://alpha.test/mcp", Auth::Bearer),
    );
    config.upstreams.insert(
        "beta".into(),
        http_upstream("https://beta.test/mcp", Auth::Bearer),
    );
    config.profiles.insert("sre".into(), vec!["alpha".into()]);
    config.save(dir.path()).await.unwrap();

    let (_, gateway, reloader) = setup(dir.path(), None, None).await;
    let alpha = gateway.connection("alpha").unwrap();
    let beta = gateway.connection("beta").unwrap();
    let before = gateway.filter("sre").unwrap();
    assert!(before.allows_server("alpha"));
    assert!(!before.allows_server("beta"));

    config.profiles.insert("sre".into(), vec!["beta".into()]);
    config.save(dir.path()).await.unwrap();
    reloader.sync().await;

    assert_eq!(gateway.connection_count(), 2);
    assert!(gateway.connection("alpha").unwrap().same_instance(&alpha));
    assert!(gateway.connection("beta").unwrap().same_instance(&beta));
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(!alpha.is_closed());
    assert!(!beta.is_closed());
    let after = gateway.filter("sre").unwrap();
    assert!(after.allows_server("beta"));
    assert!(after.allows_tool("beta", "anything"));
    assert!(!after.allows_server("alpha"));
    assert!(!after.allows_tool("alpha", "anything"));
    gateway.close().await;
}
